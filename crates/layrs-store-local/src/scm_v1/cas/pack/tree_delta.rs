//! Trees stored as deltas: the binary body of one version of a folder
//! (`tree_codec::encode_tree_binary`) as its differences from another Tree of the
//! same pack, its base.
//!
//! A delta is a run of edits, `varint keep, varint drop, varint add, bytes
//! added`: each copies `keep` bytes of the base, passes over `drop` and adds
//! its own. Together they go through the whole base once, so a rebuilt body is
//! never longer than the base and the delta together. A base is always stored
//! in full: rebuilding a Tree reads two records.
use super::super::tree_codec::TreeEntries;
use super::metadata::{Checked, MetadataReader};
use super::*;

/// The smallest body stored as a delta or used as a base: smaller Trees share a
/// block, where they already compress against each other.
const MIN_BODY: usize = BLOCK_TARGET;

/// A delta takes at most this part of the body it stands for: a larger one
/// means the folder has moved away from its base, and the next base is due.
const MAX_SHARE: usize = 16;

/// Whether a Tree whose body has `length` bytes may be a delta or a base.
pub(in crate::scm_v1::cas) fn is_wide(length: usize) -> bool {
    length >= MIN_BODY
}

/// `body` as a delta against `base`, proven to rebuild it. `None` when a delta
/// is not worth it: a small body, or too much of it differs.
pub(in crate::scm_v1::cas) fn encode(base: &[u8], body: &[u8]) -> Option<Vec<u8>> {
    if !is_wide(body.len()) {
        return None;
    }
    let limit = body.len() / MAX_SHARE;
    let (mut old, mut new) = (TreeEntries::new(base)?, TreeEntries::new(body)?);
    let mut edits = Edits {
        base,
        body,
        kept: 0,
        base_end: 0,
        body_end: 0,
        delta: Vec::new(),
    };
    if base[..old.position()] == body[..new.position()] {
        edits.keep(0, 0, old.position());
    }
    let (mut left, mut right) = (old.next(), new.next());
    while let (Some(before), Some(after)) = (left, right) {
        let order = old.name().cmp(new.name());
        if order.is_eq() && before == after {
            let length = before.len();
            edits.keep(old.position() - length, new.position() - length, length);
        }
        if edits.delta.len() + (new.position() - edits.body_end) > limit {
            return None;
        }
        if order.is_le() {
            left = old.next();
        }
        if order.is_ge() {
            right = new.next();
        }
    }
    let delta = edits.finish();
    (delta.len() <= limit && apply(base, &delta)? == body).then_some(delta)
}

/// The edits written so far, and the run of kept bytes not written yet, which
/// ends at `base_end` in the base and at `body_end` in the body.
struct Edits<'a> {
    base: &'a [u8],
    body: &'a [u8],
    kept: usize,
    base_end: usize,
    body_end: usize,
    delta: Vec<u8>,
}

impl Edits<'_> {
    /// Keeps `length` bytes, at `base_at` in the base and `body_at` in the
    /// body; what was passed over since the last kept ones is an edit.
    fn keep(&mut self, base_at: usize, body_at: usize, length: usize) {
        if (base_at, body_at) != (self.base_end, self.body_end) {
            self.write_edit(base_at, body_at);
        }
        self.kept += length;
        self.base_end = base_at + length;
        self.body_end = body_at + length;
    }

    /// Writes the kept run, then what differs up to `base_at` and `body_at`.
    fn write_edit(&mut self, base_at: usize, body_at: usize) {
        let added = &self.body[self.body_end..body_at];
        put_varint(&mut self.delta, self.kept as u64);
        put_varint(&mut self.delta, (base_at - self.base_end) as u64);
        put_varint(&mut self.delta, added.len() as u64);
        self.delta.extend_from_slice(added);
        self.kept = 0;
    }

    fn finish(mut self) -> Vec<u8> {
        self.write_edit(self.base.len(), self.body.len());
        self.delta
    }
}

/// The body `delta` stands for, from its base's. `None` when the edits do not
/// go through exactly the whole base.
pub(in crate::scm_v1::cas) fn apply(base: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::with_capacity(base.len() + delta.len());
    let (mut base, mut edits) = (Reader::new(base), Reader::new(delta));
    while edits.remaining() > 0 {
        let keep = usize::try_from(edits.varint()?).ok()?;
        body.extend_from_slice(base.take(keep)?);
        let drop = usize::try_from(edits.varint()?).ok()?;
        base.take(drop)?;
        body.extend_from_slice(edits.bytes()?);
    }
    (base.remaining() == 0).then_some(body)
}

/// Which Trees of a pack are deltas: each one's position among the pack's
/// Trees and that of its base, by increasing position.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TreeDeltas(Vec<(u32, u32)>);

impl TreeDeltas {
    /// The section of `deltas`, in any order: each Tree's id and its base's.
    pub(super) fn build(
        deltas: &[([u8; 32], [u8; 32])],
        explicit: &ExplicitRecords,
    ) -> Checked<Self> {
        let code = kind_code(StoreObjectKind::Tree);
        let trees = explicit.range(code);
        let position = |id| Some((explicit.find(code, id)? - trees.start) as u32);
        let mut deltas = deltas
            .iter()
            .map(|(tree, base)| Some((position(tree)?, position(base)?)))
            .collect::<Option<Vec<_>>>()
            .ok_or("a Tree delta or its base is not in the pack")?;
        deltas.sort_unstable();
        Self::checked(deltas, trees.len())
    }

    /// Positions are in range and in order, and no base is itself a delta: no
    /// chain, no cycle.
    fn checked(deltas: Vec<(u32, u32)>, trees: usize) -> Checked<Self> {
        let ordered = deltas.windows(2).all(|pair| pair[0].0 < pair[1].0);
        let known = |position: u32| (position as usize) < trees;
        let section = Self(deltas);
        let sound = ordered
            && section.0.iter().all(|&(tree, base)| {
                known(tree) && known(base) && section.base_of(base as usize).is_none()
            });
        if sound {
            Ok(section)
        } else {
            Err("pack Tree deltas are invalid")
        }
    }

    /// The position of the base of the Tree at `position`; `None` for a Tree
    /// stored in full.
    pub(super) fn base_of(&self, position: usize) -> Option<usize> {
        self.0
            .binary_search_by_key(&position, |(tree, _)| *tree as usize)
            .ok()
            .map(|found| self.0[found].1 as usize)
    }

    /// The positions of the deltas' bases, one per delta.
    pub(super) fn bases(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().map(|(_, base)| *base as usize)
    }

    pub(super) fn write(&self, metadata: &mut Vec<u8>) {
        put_varint(metadata, self.0.len() as u64);
        for (tree, base) in &self.0 {
            put_varint(metadata, u64::from(*tree));
            put_varint(metadata, u64::from(*base));
        }
    }

    pub(super) fn read(
        reader: &mut MetadataReader<'_>,
        explicit: &ExplicitRecords,
    ) -> CasResult<Self> {
        let trees = explicit.range(kind_code(StoreObjectKind::Tree)).len();
        let count = reader.count(trees as u64)?;
        let mut deltas = Vec::with_capacity(count);
        for _ in 0..count {
            let tree = reader.varint(u64::from(u32::MAX))? as u32;
            let base = reader.varint(u64::from(u32::MAX))? as u32;
            deltas.push((tree, base));
        }
        reader.checked(Self::checked(deltas, trees))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::{FileId, RepoPathComponent, TreeEntry, TreeEntryTarget};
    use std::collections::BTreeMap;

    /// A fixed pseudo-random sequence.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as usize % bound
        }

        fn name(&mut self) -> String {
            format!("{:07x}", self.below(1 << 28))
        }

        fn folder(&mut self, entries: usize) -> BTreeMap<String, usize> {
            (0..entries).map(|n| (self.name(), n)).collect()
        }
    }

    fn tree(folder: &BTreeMap<String, usize>) -> Tree {
        let entries = folder.iter().map(|(name, content)| {
            let file = FileId::from_bytes(&content.to_le_bytes());
            let name = RepoPathComponent::parse(name.as_str()).unwrap();
            TreeEntry::new(name, TreeEntryTarget::file(file), false)
        });
        Tree::new(entries.collect()).unwrap()
    }

    /// Whatever entries arrive, leave or change, both ends included, a delta
    /// rebuilds the very same body. Damaged, or on a damaged base, it rebuilds
    /// nothing the Tree's id accepts, and never more than both hold.
    #[test]
    fn a_delta_rebuilds_its_tree_or_nothing() {
        let mut random = Random(7);
        for _ in 0..20 {
            let mut folder = random.folder(600);
            let base = encode_tree_binary(&tree(&folder));
            for edit in 0..=random.below(6) {
                match random.below(5) {
                    0 => drop(folder.pop_first()),
                    1 => drop(folder.pop_last()),
                    2 => drop(folder.insert(format!("z{edit}"), edit)),
                    3 => drop(folder.insert(random.name(), edit)),
                    _ => *folder.values_mut().nth(random.below(500)).unwrap() += 1,
                }
            }
            let version = tree(&folder);
            let id = StoreObjectId::Tree(version.id().clone());
            let body = encode_tree_binary(&version);
            let delta = encode(&base, &body).unwrap();
            assert_eq!(apply(&base, &delta).unwrap(), body);
            for _ in 0..20 {
                let (mut base, mut delta) = (base.clone(), delta.clone());
                let damaged = [&mut base, &mut delta].into_iter().nth(random.below(2));
                let damaged = damaged.unwrap();
                let at = random.below(damaged.len());
                damaged[at] ^= 1 << random.below(8);
                let Some(rebuilt) = apply(&base, &delta) else {
                    continue;
                };
                assert!(rebuilt.len() <= base.len() + delta.len());
                assert!(rebuilt == body || decode_tree_binary(&id, &rebuilt).is_err());
            }
        }
    }

    /// A folder gets a new base once a sixteenth of it differs; a small one is
    /// always stored in full.
    #[test]
    fn a_distant_or_small_tree_has_no_delta() {
        let mut random = Random(11);
        let mut has_delta = |entries: usize, changed: usize| {
            let mut folder = random.folder(entries);
            let base = encode_tree_binary(&tree(&folder));
            for content in folder.values_mut().take(changed) {
                *content += 1;
            }
            encode(&base, &encode_tree_binary(&tree(&folder))).is_some()
        };
        assert!(has_delta(1_000, 60));
        assert!(!has_delta(1_000, 65));
        assert!(!has_delta(300, 1));
    }
}
