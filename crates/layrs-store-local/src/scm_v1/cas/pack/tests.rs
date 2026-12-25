use super::identity::HISTORY_KEY_BYTES;
use super::*;

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "layrs-pack-test-{}-{name}-{}",
        std::process::id(),
        STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

struct Written {
    path: PathBuf,
    file: fs::File,
    sealed: SealedPack,
}

impl Written {
    fn source(&self) -> PackSource<'_> {
        PackSource::File(&self.file)
    }
}

impl Drop for Written {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn write(name: &str, build: impl FnOnce(&mut PackBuilder, &mut fs::File)) -> Written {
    let path = temp_path(name);
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let mut builder = PackBuilder::start(&mut file).unwrap();
    build(&mut builder, &mut file);
    let sealed = builder.finish(&mut file).unwrap();
    file.sync_all().unwrap();
    Written { path, file, sealed }
}

/// The metadata of a pack image, whose length ends it.
fn metadata_of(image: &[u8]) -> &[u8] {
    let (image, length) = image.split_at(image.len() - TRAILER_LEN as usize);
    let length = u64::from_le_bytes(length.try_into().unwrap()) as usize;
    &image[image.len() - length..]
}

fn chunk(text: &str) -> Chunk {
    Chunk::new(text.as_bytes().to_vec()).unwrap()
}

/// History records and their section: one entry per record, sorted by
/// (Space, sequence), Spaces in a sorted table.
#[test]
fn history_records_round_trip_with_their_section() {
    let path = temp_path("history");
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let mut builder = PackBuilder::start(&mut file).unwrap();
    let empty = Tree::new(vec![]).unwrap();
    let tree = CanonicalObject::Tree(empty.clone());
    let tree_id = id_of(&tree.object_id());
    builder
        .add_record(
            &mut file,
            StoreObjectKind::Tree,
            tree_id,
            &encode_tree_binary(&empty),
            None,
        )
        .unwrap();
    let records = [
        (OPERATION_KIND, short(7), 5, Some("space:b")),
        (OBSERVATION_KIND, short(3), 6, None),
        (OPERATION_KIND, short(1), 9, Some("space:a")),
        (OBSERVATION_KIND, short(9), 2, Some("space:b")),
    ];
    for (code, key, sequence, space) in records {
        builder
            .add_history_record(
                &mut file,
                code,
                key,
                format!("{{\"n\":{sequence}}}").as_bytes(),
                sequence,
                space.map(str::to_owned),
            )
            .unwrap();
    }
    builder.finish(&mut file).unwrap();
    file.sync_all().unwrap();
    let index = load(PackSource::File(&file), &path).unwrap();
    assert_eq!(index.history.spaces, ["space:a", "space:b"]);
    let listed: Vec<(u8, [u8; 32], u64, Option<&str>)> = index
        .history
        .entries
        .iter()
        .map(|entry| {
            let (code, key, _) = index.explicit.get(entry.ordinal as usize).unwrap();
            (code, *key, entry.sequence, index.history.space_of(entry))
        })
        .collect();
    assert_eq!(
        listed,
        [
            (OBSERVATION_KIND, short(3), 6, None),
            (OPERATION_KIND, short(1), 9, Some("space:a")),
            (OBSERVATION_KIND, short(9), 2, Some("space:b")),
            (OPERATION_KIND, short(7), 5, Some("space:b")),
        ]
    );
    for entry in &index.history.entries {
        let (_, _, location) = index.explicit.get(entry.ordinal as usize).unwrap();
        let block = read_block(PackSource::File(&file), &path, &index, location.block).unwrap();
        let body = record_body(&block, location, &path).unwrap();
        // Stored binary, its canonical bytes as written.
        assert_eq!(
            history_canonical(body, &path).unwrap(),
            format!("{{\"n\":{}}}", entry.sequence).as_bytes()
        );
    }
    let _ = fs::remove_file(&path);

    // Two records may not share a sequence.
    let mut sink = Vec::new();
    let mut twice = PackBuilder::start(&mut sink).unwrap();
    twice
        .add_history_record(&mut sink, OPERATION_KIND, short(1), b"{\"x\":1}", 4, None)
        .unwrap();
    twice
        .add_history_record(&mut sink, OBSERVATION_KIND, short(2), b"{\"y\":1}", 4, None)
        .unwrap();
    assert!(twice.finish(&mut sink).is_err());
    // A history key is stored in 16 bytes: the index holds them, not 32,
    // and a key with more is refused.
    let metadata = |key: [u8; 32]| {
        let mut sink = Vec::new();
        let mut builder = PackBuilder::start(&mut sink).unwrap();
        builder
            .add_history_record(&mut sink, OPERATION_KIND, key, b"{\"x\":1}", 1, None)
            .unwrap();
        builder
            .finish(&mut sink)
            .map(|_| metadata_of(&sink).to_vec())
    };
    let stored = metadata(short(5)).unwrap();
    assert!(
        stored
            .windows(HISTORY_KEY_BYTES)
            .any(|window| window == [5; 16])
    );
    assert!(!stored.windows(32).any(|window| window == short(5)));
    let mut long = short(5);
    long[31] = 1;
    assert!(metadata(long).is_err());
}

/// A history key as `history_key` makes them: 16 bytes, then zeros.
fn short(byte: u8) -> [u8; 32] {
    let mut key = [0_u8; 32];
    key[..HISTORY_KEY_BYTES].fill(byte);
    key
}

fn id_of(object: &StoreObjectId) -> [u8; 32] {
    raw_digest(object).unwrap()
}

fn verified(written: &Written) -> PackIndex {
    verify_written(written.source(), &written.path, &written.sealed).unwrap()
}

fn read(written: &Written, index: &PackIndex, location: Location) -> Vec<u8> {
    let block = read_block(written.source(), &written.path, index, location.block).unwrap();
    record_body(&block, location, &written.path)
        .unwrap()
        .to_vec()
}

#[test]
fn mixed_kinds_round_trip_across_block_boundaries() {
    // ~300 records of ~100 bytes overflow two 16 KiB blocks; a 20 KiB
    // record gets a block of its own.
    let chunks: Vec<Chunk> = (0..300)
        .map(|index| chunk(&format!("{index:04} {}", "x".repeat(90 + index % 7))))
        .collect();
    let large = Chunk::new(vec![7_u8; 20 * 1024]).unwrap();
    let written = write("mixed", |builder, file| {
        for value in &chunks {
            let id = id_of(&StoreObjectId::ChunkRaw(value.id().clone()));
            builder
                .add_record(file, StoreObjectKind::ChunkRaw, id, value.bytes(), None)
                .unwrap();
        }
        let id = id_of(&StoreObjectId::ChunkRaw(large.id().clone()));
        let encoded = EncodedBlock::encode(large.bytes()).unwrap();
        builder
            .add_record(
                file,
                StoreObjectKind::ChunkRaw,
                id,
                large.bytes(),
                Some(encoded),
            )
            .unwrap();
        builder
            .add_record(file, StoreObjectKind::Tree, [3; 32], b"{\"tree\":1}", None)
            .unwrap();
    });
    let index = verified(&written);
    assert!(index.blocks.len() >= 3, "{} blocks", index.blocks.len());
    assert!(
        index
            .blocks
            .iter()
            .all(|block| block.raw_len as usize <= BLOCK_TARGET
                || block.raw_len as usize == 20 * 1024)
    );
    assert_eq!(index.logical_count(), 302);
    for value in chunks.iter().chain([&large]) {
        let id = id_of(&StoreObjectId::ChunkRaw(value.id().clone()));
        let ordinal = index.explicit.find(1, &id).unwrap();
        let (kind, found, location) = index.explicit.get(ordinal).unwrap();
        assert_eq!((kind, found), (1, &id));
        assert_eq!(read(&written, &index, location), value.bytes());
    }
    let tree = index.explicit.find(3, &[3; 32]).unwrap();
    assert_eq!(
        tree, 301,
        "kind-major ordinals: the tree follows every chunk"
    );
    assert!(index.explicit.find(3, &[4; 32]).is_none());
    assert!(index.explicit.find(2, &[3; 32]).is_none());
}

#[test]
fn incompressible_blocks_are_stored_raw() {
    let mut noise = Vec::with_capacity(30 * 1024);
    let mut state = 0x1234_5678_u32;
    for _ in 0..30 * 1024 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        noise.push((state >> 24) as u8);
    }
    let written = write("raw", |builder, file| {
        builder
            .add_record(file, StoreObjectKind::ChunkRaw, [1; 32], &noise, None)
            .unwrap();
    });
    let index = verified(&written);
    assert_eq!(index.blocks[0].stored_len, index.blocks[0].raw_len);
    let location = index.explicit.get(0).unwrap().2;
    assert_eq!(read(&written, &index, location), noise);
}

#[test]
fn file_records_answer_by_file_chunk_and_manifest_id() {
    let bytes = b"hello file record".to_vec();
    let value = chunk("hello file record");
    let file_id = layrs_core::scm::FileId::from_bytes(&bytes);
    let manifest = FileManifest::from_chunks(Recipe::Fixed.chunking(), &[value.clone()]).unwrap();
    assert_eq!(Recipe::of(&manifest), Some(Recipe::Fixed));
    let other = chunk("explicit manifest file");
    let other_manifest = FileManifest::from_chunks(
        layrs_core::scm::ChunkingDescriptor::deterministic_fixed(512 * 1024).unwrap(),
        &[other.clone()],
    )
    .unwrap();
    assert_eq!(Recipe::of(&other_manifest), None);
    let manifest_id = id_of(&StoreObjectId::FileManifest(manifest.id().clone()));
    let written = write("files", |builder, file| {
        builder
            .add_file(
                file,
                FileIdentity {
                    file_id: id_of_file(&file_id),
                    chunk_id: id_of(&StoreObjectId::ChunkRaw(value.id().clone())),
                    recipe: Recipe::Fixed,
                    manifest_id,
                },
                &bytes,
                None,
            )
            .unwrap();
        let other_manifest_id = id_of(&StoreObjectId::FileManifest(other_manifest.id().clone()));
        let encoded =
            encode_object(&CanonicalObject::FileManifest(other_manifest.clone())).unwrap();
        builder
            .add_record(
                file,
                StoreObjectKind::FileManifest,
                other_manifest_id,
                &encoded,
                None,
            )
            .unwrap();
        builder.add_manifest_file(
            id_of_file(other_manifest.file_id()),
            other_manifest_id,
            other_manifest.byte_length(),
        );
    });
    let index = verified(&written);
    assert_eq!(index.logical_count(), 3);
    let file = index.files.find(&id_of_file(&file_id)).unwrap();
    assert_eq!(index.chunk_alias_ordinal(file), 1);
    assert_eq!(index.manifest_alias_ordinal(file), 2);
    let record = index.files.records[file];
    assert_eq!(read(&written, &index, record.location), bytes);
    assert_eq!(
        index
            .files
            .find_chunk(&id_of(&StoreObjectId::ChunkRaw(value.id().clone()))),
        Some(file)
    );
    assert!(index.files.find_chunk(&[9; 32]).is_none());
    let candidates: Vec<_> = index.files.manifest_candidates(&manifest_id).collect();
    assert_eq!(candidates, vec![file]);
    let rebuilt =
        synthesize_manifest(&file_id, value.id(), bytes.len() as u64, record.recipe).unwrap();
    assert_eq!(rebuilt, manifest);
    let entries = index
        .manifests
        .of_file(&id_of_file(other_manifest.file_id()));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].byte_length, other_manifest.byte_length());
    assert_eq!(entries[0].ordinal, 0);
    assert!(index.manifests.of_file(&id_of_file(&file_id)).is_empty());
}

fn id_of_file(file_id: &layrs_core::scm::FileId) -> [u8; 32] {
    hex_digest(file_id.as_str().strip_prefix("blake3:").unwrap()).unwrap()
}

#[test]
fn a_damaged_block_fails_alone() {
    let first: Vec<Chunk> = (0..200)
        .map(|i| chunk(&format!("first {i} {}", "a".repeat(100))))
        .collect();
    let written = write("damaged", |builder, file| {
        for value in &first {
            let id = id_of(&StoreObjectId::ChunkRaw(value.id().clone()));
            builder
                .add_record(file, StoreObjectKind::ChunkRaw, id, value.bytes(), None)
                .unwrap();
        }
    });
    let index = verified(&written);
    assert!(index.blocks.len() >= 2);
    // Flip a stored byte of block 0.
    let at = index.blocks[0].offset + 3;
    let mut byte = [0_u8; 1];
    written
        .source()
        .read_at(&written.path, at, &mut byte)
        .unwrap();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&written.path)
        .unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(&[byte[0] ^ 0x40]).unwrap();
    drop(file);
    let error = read_block(written.source(), &written.path, &index, 0).unwrap_err();
    assert!(matches!(error, CasError::PackCorruption { .. }), "{error}");
    assert!(read_block(written.source(), &written.path, &index, 1).is_ok());
    let by_block = index.records_by_block();
    assert!(!by_block[0].is_empty() && !by_block[1].is_empty());
    // The metadata is untouched: it still loads.
    assert!(load(written.source(), &written.path).is_ok());
}

#[test]
fn damaged_or_truncated_metadata_is_corruption() {
    let written = write("index", |builder, file| {
        builder
            .add_record(file, StoreObjectKind::Tree, [5; 32], b"tree", None)
            .unwrap();
    });
    let refused = || {
        let error = verify_written(written.source(), &written.path, &written.sealed);
        assert!(matches!(error, Err(CasError::PackCorruption { .. })));
    };
    let length = written.file.metadata().unwrap().len();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&written.path)
        .unwrap();
    // A changed byte of an id still decodes, to another digest.
    file.seek(SeekFrom::Start(length - TRAILER_LEN - 20))
        .unwrap();
    file.write_all(&[0xee]).unwrap();
    assert!(load(written.source(), &written.path).is_ok());
    refused();
    for cut in [5, length - HEADER_LEN, length] {
        file.set_len(length - cut).unwrap();
        refused();
    }
}

#[test]
fn untrusted_metadata_is_bounded_and_ordered() {
    let decoded = |metadata: Vec<u8>| {
        let file_len = HEADER_LEN + metadata.len() as u64 + TRAILER_LEN;
        decode(Path::new("pack"), file_len, &metadata)
    };
    // No blocks, one tree kind with two unsorted ids.
    let mut unsorted = vec![0, 1, 3, 2];
    unsorted.extend_from_slice(&[2; 32]);
    unsorted.extend_from_slice(&[1; 32]);
    assert!(decoded(unsorted).is_err());
    // An entry naming a missing block.
    let mut missing = vec![0, 1, 3, 1];
    missing.extend_from_slice(&[1; 32]);
    missing.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0]);
    assert!(decoded(missing).is_err());
    // A non-minimal varint.
    assert!(decoded(vec![0x80, 0x00, 0, 0, 0, 0, 0]).is_err());
    // Empty but well formed: no block, kind, file, FileId, Space, history
    // record or Tree delta.
    assert!(decoded(vec![0; 7]).is_ok());
    // Trailing bytes.
    assert!(decoded(vec![0; 8]).is_err());
}

/// `written`'s metadata decoded after `patch`: only the structural refusals
/// can catch it.
fn resealed(written: &Written, patch: impl FnOnce(&mut Vec<u8>)) -> CasResult<PackIndex> {
    let image = fs::read(&written.path).unwrap();
    let mut metadata = metadata_of(&image).to_vec();
    patch(&mut metadata);
    decode(Path::new("resealed"), image.len() as u64, &metadata)
}

fn replace_id(metadata: &mut [u8], from: [u8; 32], to: [u8; 32]) -> usize {
    let at = metadata
        .windows(32)
        .position(|window| window == from)
        .expect("the id is in the metadata");
    metadata[at..at + 32].copy_from_slice(&to);
    at
}

fn refused(decoded: CasResult<PackIndex>, reason: &str) {
    match decoded {
        Err(CasError::PackCorruption { reason: found, .. }) => {
            assert!(found.contains(reason), "{found}")
        }
        other => panic!("expected {reason:?}, got {other:?}"),
    }
}

/// The base of a delta is another Tree its pack holds in full: a chain, a
/// cycle, a missing Tree or a repeated one is neither read nor written.
#[test]
fn a_delta_is_against_a_full_tree_of_its_pack() {
    let build = |builder: &mut PackBuilder, sink: &mut dyn Write, base: u8| {
        let mut sink = sink;
        builder
            .add_record(&mut sink, StoreObjectKind::Tree, [1; 32], b"base", None)
            .unwrap();
        for (id, base) in [(2, 1), (3, base)] {
            builder
                .add_tree_delta(&mut sink, [id; 32], [base; 32], b"delta")
                .unwrap();
        }
    };
    let written = write("deltas", |builder, file| build(builder, file, 1));
    let index = verified(&written);
    assert_eq!(
        [0, 1, 2].map(|ordinal| index.delta_base(ordinal)),
        [None, Some(0), Some(0)]
    );
    // The section ends the metadata: each delta's position, then its base's.
    let with_deltas = |deltas: [u8; 4]| {
        resealed(&written, |metadata| {
            let at = metadata.len() - 4;
            assert_eq!(metadata[at..], [1, 0, 2, 0]);
            metadata[at..].copy_from_slice(&deltas);
        })
    };
    assert!(with_deltas([1, 0, 2, 0]).is_ok());
    for deltas in [
        [1, 0, 2, 1],
        [1, 2, 2, 1],
        [1, 1, 2, 0],
        [1, 0, 2, 3],
        [1, 0, 3, 0],
        [1, 0, 1, 0],
    ] {
        refused(with_deltas(deltas), "Tree deltas are invalid");
    }
    for base in [2, 9] {
        let mut sink = Vec::new();
        let mut builder = PackBuilder::start(&mut sink).unwrap();
        build(&mut builder, &mut sink, base);
        assert!(builder.finish(&mut sink).is_err());
    }
}

/// A whole record, a single-chunk record and an explicit chunk
/// round-trip; a ChunkId equal to a whole record's FileId, as a record's
/// chunk or an explicit chunk, is refused.
#[test]
fn whole_records_round_trip_and_ambiguous_ids_are_refused() {
    let id = |label: &str| *blake3::hash(label.as_bytes()).as_bytes();
    let (whole, single, single_chunk, explicit) = (
        id("whole"),
        id("single"),
        id("single chunk"),
        id("explicit"),
    );
    let written = write("whole", |builder, file| {
        builder
            .add_file(
                file,
                FileIdentity {
                    file_id: whole,
                    chunk_id: whole,
                    recipe: Recipe::Whole,
                    manifest_id: id("whole manifest"),
                },
                b"whole bytes",
                None,
            )
            .unwrap();
        builder
            .add_file(
                file,
                FileIdentity {
                    file_id: single,
                    chunk_id: single_chunk,
                    recipe: Recipe::Single,
                    manifest_id: id("single manifest"),
                },
                b"single bytes",
                None,
            )
            .unwrap();
        builder
            .add_record(file, StoreObjectKind::ChunkRaw, explicit, b"explicit", None)
            .unwrap();
    });
    let index = verified(&written);
    let whole_file = index.files.find(&whole).unwrap();
    assert_eq!(index.files.records[whole_file].recipe, Recipe::Whole);
    assert_eq!(index.files.find_chunk(&whole), Some(whole_file));
    assert_eq!(
        index.files.find_chunk(&single_chunk),
        index.files.find(&single)
    );
    assert!(index.files.find_chunk(&explicit).is_none());
    assert!(resealed(&written, |_| ()).is_ok());
    refused(
        resealed(&written, |metadata| {
            replace_id(metadata, explicit, whole);
        }),
        "also a whole file record",
    );
    refused(
        resealed(&written, |metadata| {
            replace_id(metadata, single_chunk, whole);
        }),
        "also a whole file record",
    );
    refused(
        resealed(&written, |metadata| {
            // The single record's recipe code precedes its chunk id.
            let at = replace_id(metadata, single_chunk, single_chunk);
            metadata[at - 1] = Recipe::Whole.code() + 1;
        }),
        "unknown recipe",
    );
    // The metadata ends with the ChunkId order (the single record), the
    // manifest order (both records) and four empty sections.
    let with_orders = |change: fn(&mut [u8])| {
        resealed(&written, |metadata| {
            let at = metadata.len() - 7;
            assert_eq!(metadata[at + 3..], [0; 4]);
            change(&mut metadata[at..at + 3]);
        })
    };
    refused(
        with_orders(|orders| orders[0] = 1 - orders[0]),
        "also a whole file record",
    );
    refused(
        with_orders(|orders| orders[2] = orders[1]),
        "manifest aliases are not sorted",
    );
}

#[test]
fn pack_names_are_strict() {
    assert!(valid_pack_name(OsStr::new(
        "pack-0123456789abcdef0123456789abcdef.pack"
    )));
    assert!(!valid_pack_name(OsStr::new(
        "pack-0123456789abcdef0123456789abcdef.tmp"
    )));
    assert!(!valid_pack_name(OsStr::new("pack-0123.pack")));
    assert!(valid_pack_name(&new_pack_name()));
}
