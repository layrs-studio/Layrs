//! The versions of a large folder in consolidated packs: one Tree in full, the
//! others as deltas against it.
use layrs_core::scm::{
    Chunk, ChunkingDescriptor, FileId, FileManifest, RepoPathComponent, StoreId, Tree, TreeEntry,
    TreeEntryTarget,
};
use layrs_store::scm::{
    CanonicalObject, ScmReader, ScmRepository, StoreObjectId, TransactionId, WriteBatch,
};
use layrs_store_local::scm_v1::{
    CasLocation, FsckFindingCode, FsckOptions, MaintenanceOutcome, NativeCas, NativeScmRepository,
    forget_loaded_packs, fsck_existing, init, maintain_explicit, open, set_inline_pack_limit,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

mod common;
use common::{TestRoot, assert_fsck_clean};

/// A folder's entries: each name and the File it holds, by number.
type Folder = BTreeMap<String, usize>;

/// A Store of which every pack is a file, with the Files its folders hold.
struct Fixture {
    root: TestRoot,
    files: Vec<FileId>,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let (fixture, files) = Self::before_its_files(label);
        fixture.put(files);
        fixture
    }

    /// The Store without any pack, and the objects of its Files.
    fn before_its_files(label: &str) -> (Self, Vec<CanonicalObject>) {
        let root = TestRoot::new(label);
        set_inline_pack_limit(&root.0, Some(0));
        init(&root.0, StoreId::parse(format!("store:{label}")).unwrap()).unwrap();
        let mut files = Vec::new();
        let mut objects = Vec::new();
        for number in 0..50 {
            let chunks = [Chunk::whole(format!("file {number}").into_bytes()).unwrap()];
            let whole = ChunkingDescriptor::whole();
            let manifest = FileManifest::from_chunks(whole, &chunks).unwrap();
            files.push(manifest.file_id().clone());
            objects.extend(chunks.map(CanonicalObject::ChunkRaw));
            objects.push(CanonicalObject::FileManifest(manifest));
        }
        (Self { root, files }, objects)
    }

    /// One batch, so one pack.
    fn put(&self, objects: Vec<CanonicalObject>) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = format!("transaction:{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let id = TransactionId::new(id).unwrap();
        let batch = WriteBatch::new(id, objects, vec![], vec![], vec![]).unwrap();
        NativeScmRepository::new(&self.root.0)
            .apply_batch(&batch)
            .unwrap();
    }

    /// Each Tree in a batch of its own.
    fn put_each(&self, trees: &[Tree]) {
        for tree in trees {
            self.put(vec![CanonicalObject::Tree(tree.clone())]);
        }
    }

    /// Merges every sound pack into one. A pass that meets a damaged one only
    /// leaves it out of the next.
    fn maintain(&self) {
        while maintain_explicit(&self.root.0).unwrap() == MaintenanceOutcome::Abandoned {}
    }

    fn tree(&self, folder: &Folder) -> Tree {
        let entry = |(name, file): (&String, &usize)| {
            let target = TreeEntryTarget::file(self.files[file % self.files.len()].clone());
            TreeEntry::new(RepoPathComponent::parse(name).unwrap(), target, false)
        };
        Tree::new(folder.iter().map(entry).collect()).unwrap()
    }

    /// `count` versions of `folder`, each changing one File and adding one
    /// after all the others.
    fn versions(&self, mut folder: Folder, count: usize) -> Vec<Tree> {
        let names: Vec<String> = folder.keys().cloned().collect();
        (0..count)
            .map(|version| {
                *folder.get_mut(&names[version * 37 % names.len()]).unwrap() += 1;
                folder.insert(format!("z{version:04}"), version);
                self.tree(&folder)
            })
            .collect()
    }

    fn assert_reads(&self, trees: &[Tree]) {
        forget_loaded_packs();
        let repository = NativeScmRepository::new(&self.root.0);
        for tree in trees {
            assert_eq!(repository.get_tree(tree.id()).unwrap().as_ref(), Some(tree));
        }
    }

    /// Where the block holding `tree` starts in its pack, whose path comes
    /// first.
    fn block_of(&self, tree: &Tree) -> (PathBuf, usize) {
        let store = open(&self.root.0).unwrap();
        let object = StoreObjectId::Tree(tree.id().clone());
        let location = NativeCas::open(&store).unwrap().locate(&object).unwrap();
        let Some(CasLocation::Packed { pack, offset, .. }) = location else {
            panic!("the Tree is not in a pack file");
        };
        (pack, usize::try_from(offset).unwrap())
    }

    /// How many bytes the record of `tree` takes in its pack.
    fn stored_length(&self, tree: &Tree) -> u64 {
        let store = open(&self.root.0).unwrap();
        let object = StoreObjectId::Tree(tree.id().clone());
        let cas = NativeCas::open(&store).unwrap();
        cas.locate(&object).unwrap().unwrap().length()
    }

    fn packs(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(self.root.0.join("objects/packs")).unwrap();
        entries.map(|entry| entry.unwrap().path()).collect()
    }
}

/// `count` entries of short names: about 42 bytes each.
fn folder_of(count: usize) -> Folder {
    (0..count).map(|n| (format!("f{n:05}.txt"), n)).collect()
}

fn flip(path: &Path, at: usize) {
    let mut bytes = fs::read(path).unwrap();
    bytes[at] ^= 0x40;
    fs::write(path, bytes).unwrap();
}

/// Every version but the first is a delta, at the first maintenance as at the
/// next one, which adds to them; also when each version ends with a new name.
/// The versions of a small folder stay whole.
#[test]
fn the_versions_of_a_large_folder_are_deltas_of_one() {
    let fixture = Fixture::new("folder-versions");
    let large = fixture.versions(folder_of(500), 12);
    let small = fixture.versions(folder_of(100), 3);
    fixture.put_each(&small);
    for (from, to) in [(0, 8), (8, 12)] {
        fixture.put_each(&large[from..to]);
        fixture.maintain();
        assert_eq!(fixture.packs().len(), 1);
        assert!(fixture.stored_length(&large[0]) > 16 * 1024);
        for version in &large[1..to] {
            assert!(fixture.stored_length(version) < 1024);
        }
        for version in &small {
            assert!(fixture.stored_length(version) > 3 * 1024);
        }
        fixture.assert_reads(&large[..to]);
        fixture.assert_reads(&small);
        assert_fsck_clean(&fixture.root.0);
    }
}

/// A folder captured whole is one pack, which no consolidation wrote: the ones
/// nearly identical in it become deltas. Without any, the pack stays as it is.
#[test]
fn a_lone_pack_is_consolidated_for_its_near_identical_folders() {
    let lone = |label, folders: &dyn Fn(&Fixture) -> Vec<Tree>| {
        let (fixture, mut objects) = Fixture::before_its_files(label);
        let trees = folders(&fixture);
        objects.extend(trees.iter().cloned().map(CanonicalObject::Tree));
        fixture.put(objects);
        assert_eq!(fixture.packs().len(), 1);
        (fixture, trees)
    };
    let (alike, trees) = lone("alike", &|fixture| fixture.versions(folder_of(500), 8));
    let outcomes = [(); 2].map(|()| maintain_explicit(&alike.root.0).unwrap());
    let once = MaintenanceOutcome::Consolidated { packs: 1 };
    assert_eq!(outcomes, [once, MaintenanceOutcome::NothingToDo]);
    let deltas = trees.iter().filter(|tree| alike.stored_length(tree) < 1024);
    assert_eq!(deltas.count(), trees.len() - 1);
    alike.assert_reads(&trees);
    assert_fsck_clean(&alike.root.0);

    let (unrelated, trees) = lone("unrelated", &|fixture| {
        let folder = |letter| {
            (0..500)
                .map(|n| (format!("{letter}{n:05}.txt"), n))
                .collect()
        };
        ["a", "b", "c"]
            .map(|letter| fixture.tree(&folder(letter)))
            .to_vec()
    });
    let packs = unrelated.packs();
    let outcome = maintain_explicit(&unrelated.root.0).unwrap();
    assert_eq!(outcome, MaintenanceOutcome::NothingToDo);
    assert_eq!(unrelated.packs(), packs);
    unrelated.assert_reads(&trees);
}

/// A Tree one pack holds as a delta and another in full, with deltas of its
/// own: merged, it is written once, and the deltas on it are written again
/// against a Tree the new pack holds in full.
#[test]
fn packs_holding_a_tree_in_both_forms_merge() {
    let fixture = Fixture::new("both-forms");
    let versions = fixture.versions(folder_of(500), 3);
    let [first, shared, last] = &versions[..] else {
        unreachable!("three versions");
    };
    fixture.put_each(&[first.clone(), shared.clone()]);
    fixture.maintain();
    // While its first copy is damaged, a Tree is written again and that pack
    // is left out of consolidations.
    let (pack, block) = fixture.block_of(shared);
    flip(&pack, block);
    forget_loaded_packs();
    fixture.put_each(&[shared.clone(), last.clone()]);
    fixture.maintain();
    flip(&pack, block);
    fs::remove_file(fixture.root.0.join("metadata/consolidation-skipped")).unwrap();
    forget_loaded_packs();
    assert_eq!(fixture.packs().len(), 2);
    assert!(fixture.stored_length(last) < 1024);
    fixture.maintain();
    assert_eq!(fixture.packs().len(), 1);
    assert!(fixture.stored_length(first) > 16 * 1024);
    for version in [shared, last] {
        assert!(fixture.stored_length(version) < 1024);
    }
    fixture.assert_reads(&versions);
    assert_fsck_clean(&fixture.root.0);
}

/// Three versions of a folder whose Tree takes a block of its own (long names,
/// over 1 MiB together), each without one more entry near the end: the two
/// deltas share the next block, too small to compress.
fn wide_folder(label: &str) -> (Fixture, Vec<Tree>) {
    let fixture = Fixture::new(label);
    let mut folder: Folder = (0..1_200)
        .map(|n| (format!("{n:04}{}", "\u{10000}".repeat(250)), n))
        .collect();
    let versions: Vec<Tree> = (0..3)
        .map(|_| {
            let before_last = folder.keys().nth_back(1).unwrap().clone();
            folder.remove(&before_last);
            fixture.tree(&folder)
        })
        .collect();
    fixture.put_each(&versions);
    fixture.maintain();
    assert_ne!(
        fixture.block_of(&versions[0]),
        fixture.block_of(&versions[1])
    );
    (fixture, versions)
}

/// The Trees among `versions` that fsck reports as damaged in `pack`.
fn damaged_in(pack: &Path, fixture: &Fixture, versions: &[Tree]) -> Vec<Tree> {
    let report = fsck_existing(&fixture.root.0, FsckOptions::default()).unwrap();
    let reported = |tree: &&Tree| {
        report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::CasCorruption
                && finding.path.as_deref() == Some(pack)
                && finding.object_id.as_deref() == Some(tree.id().as_str())
        })
    };
    versions.iter().filter(reported).cloned().collect()
}

/// A consolidation leaves `pack` as it is, and merges the others.
fn assert_left_out(fixture: &Fixture, pack: &Path) {
    let before = fs::read(pack).unwrap();
    fixture.put_each(&fixture.versions(folder_of(10), 2));
    fixture.maintain();
    assert_eq!(fixture.packs().len(), 2);
    assert_eq!(fs::read(pack).unwrap(), before);
}

/// With its base damaged, no version reads: each error names the pack, fsck
/// reports every one of them, and no consolidation retires the pack.
#[test]
fn a_damaged_base_fails_every_delta_on_it() {
    let (fixture, versions) = wide_folder("damaged-base");
    let (pack, base) = fixture.block_of(&versions[0]);
    flip(&pack, base);
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&fixture.root.0);
    let name = pack.file_name().unwrap().to_str().unwrap();
    for version in &versions {
        let error = repository.get_tree(version.id()).unwrap_err();
        assert_eq!(error.code(), "corruption");
        assert!(error.to_string().contains(name), "{error}");
    }
    drop(repository);
    assert_eq!(damaged_in(&pack, &fixture, &versions), versions);
    assert_left_out(&fixture, &pack);
    flip(&pack, base);
    fixture.assert_reads(&versions);
}

/// A consolidation copies a delta without rebuilding its Tree, on the word of
/// its block's registered hash: one of a block that fails it is never copied.
#[test]
fn a_damaged_delta_is_never_copied() {
    let (fixture, versions) = wide_folder("damaged-delta");
    let (pack, block) = fixture.block_of(&versions[1]);
    flip(&pack, block);
    forget_loaded_packs();
    assert_eq!(damaged_in(&pack, &fixture, &versions), versions[1..]);
    assert_left_out(&fixture, &pack);
}
