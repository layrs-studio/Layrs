use super::*;

fn digest(seed: &str) -> String {
    format!("blake3:{}", blake3::hash(seed.as_bytes()).to_hex())
}

fn tree(names: &[&str]) -> Tree {
    let entries = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let id = digest(name);
            let target = match index % 5 {
                0 => TreeEntryTarget::file(FileId::parse(id).unwrap()),
                1 => TreeEntryTarget::tree(TreeId::parse(id).unwrap()),
                2 => TreeEntryTarget::conflict(ConflictId::parse(id).unwrap()),
                3 => TreeEntryTarget::symlink(SymlinkId::parse(id).unwrap()),
                _ => TreeEntryTarget::tombstone(TombstoneId::parse(id).unwrap()),
            };
            TreeEntry::new(
                RepoPathComponent::parse(*name).unwrap(),
                target,
                index % 2 == 0,
            )
        })
        .collect();
    Tree::new(entries).unwrap()
}

fn id(tree: &Tree) -> StoreObjectId {
    StoreObjectId::Tree(tree.id().clone())
}

/// A binary Tree record decodes to the same Tree (every target kind,
/// executable bits, shared prefixes, non-ASCII names), its bounds are its
/// first and last names, and the empty Tree encodes too.
#[test]
fn binary_trees_round_trip() {
    for names in [
        vec![],
        vec!["a"],
        vec!["f0.txt", "f1.txt", "f10.txt", "f2.txt", "g"],
        vec!["caf\u{e9}", "caf\u{e9}s", "\u{1f600}x", "z"],
        vec!["src", "src.rs", "srcs", "t"],
    ] {
        let tree = tree(&names);
        let body = encode_tree_binary(&tree);
        assert_eq!(
            decode_tree_binary(&id(&tree), &body).unwrap(),
            CanonicalObject::Tree(tree.clone()),
            "{names:?}"
        );
        let (first, last) = tree_binary_bounds(&body).unwrap();
        let sorted: Vec<&str> = tree.entries().iter().map(|e| e.name().as_str()).collect();
        assert_eq!(first, sorted.first().copied().unwrap_or("").as_bytes());
        assert_eq!(last, sorted.last().copied().unwrap_or("").as_bytes());
    }
    // Shared prefixes are stored once: "f10.txt" shares "f1" with
    // "f1.txt" and stores "0.txt".
    let body = encode_tree_binary(&tree(&["f1.txt", "f10.txt"]));
    assert_eq!(body.len(), 1 + (2 + 6 + 1 + 32) + (2 + 5 + 1 + 32));
}

/// Only the one encoding of a Tree decodes, and only as its own id.
#[test]
fn binary_trees_refuse_other_encodings() {
    let tree = tree(&["ab", "abc", "b"]);
    let body = encode_tree_binary(&tree);
    let expected = id(&tree);
    let entry = |shared: u8, suffix: &[u8], tag: u8, seed: &str| {
        let mut out = vec![shared, suffix.len() as u8];
        out.extend_from_slice(suffix);
        out.push(tag);
        out.extend_from_slice(blake3::hash(seed.as_bytes()).as_bytes());
        out
    };
    // The same entries, re-encoded by hand: decodes.
    let manual = [
        vec![3],
        entry(0, b"ab", 8, "ab"),
        entry(2, b"c", 1, "abc"),
        entry(0, b"b", 8 | 2, "b"),
    ]
    .concat();
    assert_eq!(manual, body);
    let damaged = [
        // A shorter shared prefix than the names share.
        [
            vec![3],
            entry(0, b"ab", 8, "ab"),
            entry(1, b"bc", 1, "abc"),
            entry(0, b"b", 10, "b"),
        ]
        .concat(),
        // Names out of order, and a repeated name.
        [
            vec![3],
            entry(0, b"abc", 1, "abc"),
            entry(0, b"ab", 8, "ab"),
            entry(0, b"b", 10, "b"),
        ]
        .concat(),
        [
            vec![3],
            entry(0, b"ab", 8, "ab"),
            entry(0, b"ab", 1, "abc"),
            entry(0, b"b", 10, "b"),
        ]
        .concat(),
        // An empty suffix, a reserved tag bit, an unknown kind.
        [
            vec![3],
            entry(0, b"ab", 8, "ab"),
            entry(2, b"", 1, "abc"),
            entry(0, b"b", 10, "b"),
        ]
        .concat(),
        [
            vec![3],
            entry(0, b"ab", 8 | 16, "ab"),
            entry(2, b"c", 1, "abc"),
            entry(0, b"b", 10, "b"),
        ]
        .concat(),
        [
            vec![3],
            entry(0, b"ab", 5, "ab"),
            entry(2, b"c", 1, "abc"),
            entry(0, b"b", 10, "b"),
        ]
        .concat(),
        // A padded count, a trailing byte, a truncated digest.
        [vec![0x83, 0], body[1..].to_vec()].concat(),
        [body.clone(), vec![0]].concat(),
        body[..body.len() - 1].to_vec(),
        // A count past what the bytes could hold.
        [vec![0xff, 0xff, 0xff, 0xff, 0x0f], body[1..].to_vec()].concat(),
        // An invalid name.
        [vec![1], entry(0, b"a/b", 0, "x")].concat(),
    ];
    for bytes in damaged {
        assert!(decode_tree_binary(&expected, &bytes).is_err(), "{bytes:?}");
    }
    // Another Tree's bytes under this id: an id mismatch.
    let other = encode_tree_binary(&self::tree(&["ab"]));
    assert!(matches!(
        decode_tree_binary(&expected, &other),
        Err(CasError::IdMismatch { .. })
    ));
}

/// A small deterministic generator (xorshift64*): no crate needed, the
/// same cases on every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }
}

const ALPHABET: &[&str] = &[
    "a",
    "b",
    "z",
    "0",
    "9",
    ".",
    "-",
    "_",
    " ",
    "~",
    "\u{e9}",
    "\u{fc}",
    "\u{3b1}",
    "\u{4e2d}",
    "\u{1f600}",
    "\"",
    "\u{1}",
    "\t",
    "\n",
    "\r",
    "\u{8}",
    "\u{c}",
    "\\",
    "\u{1f}",
    "\u{7f}",
];

fn name(rng: &mut Rng) -> String {
    let length = if rng.below(50) == 0 {
        200 + rng.below(56)
    } else {
        1 + rng.below(12)
    };
    (0..length)
        .map(|_| ALPHABET[rng.below(ALPHABET.len() as u64) as usize])
        .collect()
}

fn random_tree(rng: &mut Rng) -> Tree {
    let mut entries = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    for _ in 0..rng.below(40) {
        let candidate = name(rng);
        let Ok(component) = RepoPathComponent::parse(candidate.clone()) else {
            continue;
        };
        if !names.insert(candidate) {
            continue;
        }
        let mut digest = [0_u8; 32];
        for byte in &mut digest {
            *byte = rng.next() as u8;
        }
        let target = match rng.below(5) {
            0 => TreeEntryTarget::file(FileId::from_digest_bytes(&digest)),
            1 => TreeEntryTarget::tree(TreeId::from_digest_bytes(&digest)),
            2 => TreeEntryTarget::conflict(ConflictId::from_digest_bytes(&digest)),
            3 => TreeEntryTarget::symlink(SymlinkId::from_digest_bytes(&digest)),
            _ => TreeEntryTarget::tombstone(TombstoneId::from_digest_bytes(&digest)),
        };
        entries.push(TreeEntry::new(component, target, rng.below(2) == 0));
    }
    Tree::new(entries).unwrap()
}

/// Random valid Trees round-trip and bound their expansion; random damage
/// to their bodies (and random bodies) never panics, and anything that
/// decodes is exactly the Tree its id names, in its one encoding.
#[test]
fn binary_tree_decoding_holds_under_random_input() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..2000 {
        let tree = random_tree(&mut rng);
        let id = StoreObjectId::Tree(tree.id().clone());
        let body = encode_tree_binary(&tree);
        assert_eq!(
            decode_tree_binary(&id, &body).unwrap(),
            CanonicalObject::Tree(tree.clone())
        );
        let expanded = tree_binary_expanded_len(&body).unwrap();
        let actual = encode_object(&CanonicalObject::Tree(tree.clone()))
            .unwrap()
            .len() as u64;
        assert_eq!(expanded, actual);
        for _ in 0..8 {
            let mut damaged = body.clone();
            match rng.below(4) {
                0 if !damaged.is_empty() => {
                    let at = rng.below(damaged.len() as u64) as usize;
                    damaged[at] ^= 1 << rng.below(8);
                }
                1 => {
                    let at = rng.below(damaged.len() as u64 + 1) as usize;
                    damaged.insert(at, rng.next() as u8);
                }
                2 if !damaged.is_empty() => {
                    let at = rng.below(damaged.len() as u64) as usize;
                    damaged.remove(at);
                }
                _ => {
                    let at = rng.below(damaged.len() as u64 + 1) as usize;
                    damaged.truncate(at);
                }
            }
            if let Ok(decoded) = decode_tree_binary(&id, &damaged) {
                let CanonicalObject::Tree(decoded) = decoded else {
                    panic!("not a Tree");
                };
                assert_eq!(decoded.id(), tree.id());
                assert_eq!(encode_tree_binary(&decoded), damaged);
            }
            let _ = tree_binary_bounds(&damaged);
            let _ = tree_binary_expanded_len(&damaged);
        }
        let garbage: Vec<u8> = (0..rng.below(200)).map(|_| rng.next() as u8).collect();
        assert!(decode_tree_binary(&id, &garbage).is_err() || garbage == body);
    }
}

/// A name longer than any valid name, rebuilt from shared prefixes, is
/// refused before it grows (the walk never holds more than one bounded
/// name).
#[test]
fn binary_tree_names_are_bounded_while_walking() {
    let mut body = Vec::new();
    put_varint(&mut body, 3);
    for (shared, suffix) in [
        (0_usize, vec![b'a'; 1000]),
        (1000, vec![b'b'; 21]),
        (0, vec![b'c']),
    ] {
        put_varint(&mut body, shared as u64);
        put_varint(&mut body, suffix.len() as u64);
        body.extend_from_slice(&suffix);
        body.push(TREE_FILE);
        body.extend_from_slice(&[7; 32]);
    }
    assert!(tree_binary_bounds(&body).is_none());
    assert!(tree_binary_expanded_len(&body).is_none());
    let id = StoreObjectId::Tree(Tree::new(vec![]).unwrap().id().clone());
    assert!(decode_tree_binary(&id, &body).is_err());
    // A suffix length of u64::MAX after a valid first name: refused, no
    // overflow.
    let mut body = Vec::new();
    put_varint(&mut body, 2);
    put_varint(&mut body, 0);
    put_varint(&mut body, 1);
    body.push(b'a');
    body.push(TREE_FILE);
    body.extend_from_slice(&[7; 32]);
    put_varint(&mut body, 1);
    put_varint(&mut body, u64::MAX);
    body.extend_from_slice(&[0; 64]);
    assert!(tree_binary_bounds(&body).is_none());
    assert!(tree_binary_expanded_len(&body).is_none());
    assert!(decode_tree_binary(&id, &body).is_err());
}
