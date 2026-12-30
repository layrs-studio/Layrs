//! Which packs a consolidation writes again as one: when a group is due, and
//! what it may cost.
use super::pack;
use super::*;
use crate::scm_v1::forced::forced;

/// The most records a batch's own consolidation rewrites. A rewrite costs about
/// 17 µs per record here (each is read, checked and remapped: 1.6 s for a pack
/// of 99,000 files, inside a `step`), where git commits without repacking: a
/// larger group waits for maintenance's geometric groups, run detached after a
/// batch.
const QUICK_REWRITE_RECORDS: u64 = 16 * 1024;

/// Registered packs that trigger a consolidation: above this count, every
/// lookup and every catalog load pays for each.
const CONSOLIDATE_AT_PACKS: usize = 6;

/// Inline packs that are merged together.
const CONSOLIDATE_INLINE_AT: usize = 8;

/// Bytes of inline packs that are merged together, whatever their count: a
/// batch keeps up to 256 KiB inline, so fewer, larger inline packs are merged
/// before the database holds much of them.
const CONSOLIDATE_INLINE_BYTES: u64 = 1024 * 1024;

/// The most bytes of packs a batch's own consolidation rewrites, under the
/// exclusive lock of the write that triggered it: readers and writers wait
/// seconds at most.
const IN_BATCH_BYTES: u64 = 64 * 1024 * 1024;

/// The most decompressed bytes it reads, verifies and recompresses:
/// compressible content is bounded by the work it costs, not by its size on
/// disk.
const IN_BATCH_RAW_BYTES: u64 = 256 * 1024 * 1024;

/// An explicit maintenance takes a pack of any size, even alone, when the wide
/// Trees it may shorten are more than one part in this many of it: as deltas
/// they give back most of their bytes.
const WIDE_TREES_SHARE: u64 = 4;

/// What one consolidation may write: its new pack's size on disk, its
/// decompressed bytes and its records (half the reader's limits always
/// apply too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    bytes: u64,
    raw: u64,
    records: u64,
}

impl Budget {
    /// Inside a batch's exclusive session, and at most `QUICK_REWRITE_RECORDS`
    /// records: a larger group waits for maintenance, started detached, as `git
    /// gc --auto` is.
    pub(crate) const IN_BATCH: Self = Self {
        bytes: IN_BATCH_BYTES,
        raw: IN_BATCH_RAW_BYTES,
        records: QUICK_REWRITE_RECORDS,
    };

    /// A maintenance pass, built outside the lock: only the reader's limits.
    pub(crate) const MAINTENANCE: Self = Self {
        bytes: u64::MAX,
        raw: u64::MAX,
        records: u64::MAX,
    };

    fn of_any_records(self) -> Self {
        Self {
            records: u64::MAX,
            ..self
        }
    }
}

/// What a pack costs a consolidation, by its size on disk first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PackStats {
    /// Bytes on disk.
    size: u64,
    records: u64,
    blocks: u64,
    /// Decompressed bytes.
    raw: u64,
    /// Bytes of the Trees rebuilt from its deltas.
    rebuilt: u64,
    /// Decompressed bytes of the Trees stored in full that may become deltas.
    wide_trees: u64,
}

impl PackStats {
    pub(super) fn of(index: &pack::PackIndex) -> Self {
        Self {
            size: index.file_len,
            records: (index.explicit.len() + index.files.len()) as u64,
            blocks: index.blocks.len() as u64,
            raw: index.raw_len(),
            rebuilt: index.rebuilt_len(),
            wide_trees: index.wide_trees_len(),
        }
    }

    fn with(self, other: Self) -> Self {
        Self {
            size: self.size.saturating_add(other.size),
            records: self.records.saturating_add(other.records),
            blocks: self.blocks.saturating_add(other.blocks),
            raw: self.raw.saturating_add(other.raw),
            rebuilt: self.rebuilt.saturating_add(other.rebuilt),
            wide_trees: self.wide_trees.saturating_add(other.wide_trees),
        }
    }

    /// Whether it holds Trees as deltas: only a consolidation writes them.
    pub(super) fn has_deltas(self) -> bool {
        self.rebuilt > 0
    }

    /// Whether its wide Trees are worth a pass of their own. A pack with deltas
    /// had one. Without any, its folders may have nothing in common: each
    /// explicit maintenance then copies it once more for nothing (0.8 s for
    /// 90,000 files).
    fn has_trees_to_shorten(self) -> bool {
        !self.has_deltas() && self.wide_trees > self.raw / WIDE_TREES_SHARE
    }

    /// Whether one new pack of this may be written within `budget`, and within
    /// half the reader's limits, so that it always loads.
    fn fits(self, budget: Budget) -> bool {
        self.size <= budget.bytes
            && self.raw.saturating_add(self.rebuilt) <= budget.raw
            && self.records <= (pack::MAX_PACK_ENTRIES / 2).min(budget.records)
            && self.blocks <= pack::MAX_PACK_BLOCKS / 2
    }
}

/// The pack a batch just registered: inline or not, and what it costs.
pub(crate) type AddedPack = (bool, PackStats);

/// A pack and its position in the catalog.
type Candidate = (PackStats, usize);

/// The registered packs a consolidation may take, each kind smallest first.
/// Inline packs never join pack files: they wait for their own merge.
#[derive(Debug, Default)]
pub(crate) struct Candidates {
    inline: Vec<Candidate>,
    files: Vec<Candidate>,
}

impl RegisteredCatalog {
    /// Whether this catalog, with the pack a batch just `added`, holds enough
    /// packs for any consolidation: counts and inline sizes only, so the common
    /// batch decides here, without walking a block or reading a file.
    pub(crate) fn many_packs(&self, added: Option<AddedPack>) -> bool {
        let registered = self
            .packs
            .iter()
            .map(|pack| (pack.pack.is_inline(), pack.pack.index.file_len));
        let added = added.map(|(inline, stats)| (inline, stats.size));
        let (mut inline_count, mut inline_bytes, mut file_count) = (0_usize, 0_u64, 0_usize);
        for (inline, size) in registered.chain(added) {
            if inline {
                inline_count += 1;
                inline_bytes = inline_bytes.saturating_add(size);
            } else {
                file_count += 1;
            }
        }
        many_inline(inline_count, inline_bytes) || file_count >= CONSOLIDATE_AT_PACKS
    }

    /// The packs a consolidation may take, leaving out the positions `excluded`
    /// (a damaged pack keeps its row and bitmaps as they are, and does not stop
    /// the others) and with the pack a batch just `added`, not in this catalog
    /// yet, at no position of it.
    pub(crate) fn candidates(&self, excluded: &[usize], added: Option<AddedPack>) -> Candidates {
        let registered = self
            .packs
            .iter()
            .enumerate()
            .filter(|(position, _)| !excluded.contains(position))
            .map(|(position, registered)| {
                let pack = &registered.pack;
                (pack.is_inline(), PackStats::of(&pack.index), position)
            });
        let added = added.map(|(inline, stats)| (inline, stats, usize::MAX));
        let mut candidates = Candidates::default();
        for (inline, stats, position) in registered.chain(added) {
            if inline {
                candidates.inline.push((stats, position));
            } else {
                candidates.files.push((stats, position));
            }
        }
        candidates.inline.sort_unstable();
        candidates.files.sort_unstable();
        candidates
    }
}

impl Candidates {
    /// The packs a batch's own consolidation takes within `budget`, positions
    /// in increasing order; empty when none is due. Of enough inline packs, as
    /// many as fit, so small batches do not consolidate every few. Else, at
    /// `CONSOLIDATE_AT_PACKS` pack files, a geometric group of files, as git's:
    /// the smallest while each next one is at most twice their total, so a
    /// large pack is rewritten only once the small ones have grown to its size.
    pub(crate) fn batch_group(&self, budget: Budget) -> Vec<usize> {
        // No maintenance may run (disabled, or a library applying batches
        // without the CLI): past twice the trigger, a batch takes a group of
        // any number of records, so the pack count stays bounded.
        let budget = if self.files.len() >= 2 * CONSOLIDATE_AT_PACKS {
            budget.of_any_records()
        } else {
            budget
        };
        let inline_bytes = self
            .inline
            .iter()
            .fold(0_u64, |total, (stats, _)| total.saturating_add(stats.size));
        if many_inline(self.inline.len(), inline_bytes) {
            // Inline packs are bounded by the inline limit, and only a batch
            // merges them: no record bound, or packs of many small records
            // would never merge.
            let group = bounded_group(&self.inline, false, budget.of_any_records());
            if group.len() >= 2 {
                return group;
            }
        }
        if self.files.len() < CONSOLIDATE_AT_PACKS {
            return Vec::new();
        }
        geometric_group(&self.files, budget)
    }

    /// Whether a maintenance pass has a group to write once a batch is done:
    /// what the batch's own consolidation could not.
    pub(crate) fn maintenance_due(&self) -> bool {
        self.files.len() >= CONSOLIDATE_AT_PACKS && !self.maintenance_group().is_empty()
    }

    /// The pack files a maintenance pass consolidates: a geometric group,
    /// within half the reader's limits only; empty when none.
    pub(crate) fn maintenance_group(&self) -> Vec<usize> {
        geometric_group(&self.files, Budget::MAINTENANCE)
    }

    /// The packs an explicit `layrs maintenance` consolidates into one, as `git
    /// gc` repacks all into one: every pack, inline or not, smallest first
    /// while their decompressed total stays within `CLUSTER_MAX_RAW`. That
    /// bounds what the user waits for, the memory and the second copy on disk,
    /// however many records they hold: a clone or an import is one pack of a
    /// whole history. A pack past it is left as it is, to the geometric groups,
    /// unless its wide Trees are worth it (`WIDE_TREES_SHARE`). A pack with no
    /// other to join is taken for such Trees only.
    pub(crate) fn whole_group(&self) -> Vec<usize> {
        let mut all = [&self.files[..], &self.inline[..]].concat();
        let mut to_shorten = Vec::new();
        for (stats, position) in &mut all {
            if stats.has_trees_to_shorten() {
                to_shorten.push(*position);
                stats.raw = 0;
            }
            // Outside the Store lock, the Trees to rebuild need no bound.
            stats.rebuilt = 0;
        }
        all.sort_unstable();
        let budget = Budget {
            raw: CLUSTER_MAX_RAW,
            ..Budget::MAINTENANCE
        };
        let group = bounded_group(&all, false, budget);
        match group[..] {
            [only] if !to_shorten.contains(&only) => Vec::new(),
            _ => group,
        }
    }
}

/// Whether enough inline packs are registered, by count or bytes, to merge
/// them.
fn many_inline(count: usize, bytes: u64) -> bool {
    count >= CONSOLIDATE_INLINE_AT || bytes >= CONSOLIDATE_INLINE_BYTES
}

/// The packs to consolidate among `by_size`: from each size tier in turn (a
/// lone small pack must not block the tiers above it), the first group of at
/// least two, each next pack at most twice the group's total. Positions in
/// increasing order.
fn geometric_group(by_size: &[Candidate], budget: Budget) -> Vec<usize> {
    (0..by_size.len())
        .map(|start| bounded_group(&by_size[start..], true, budget))
        .find(|group| group.len() >= 2)
        .unwrap_or_default()
}

/// The packs taken from `by_size` (smallest first) while the group fits
/// `budget`, and, `geometric`, while each next pack is at most twice the
/// group's total and no pack past `QUICK_REWRITE_RECORDS` holds more than twice
/// the records of the others. Without the geometric rule a pack that does not
/// fit is skipped, so one oversized pack never blocks the others. Positions in
/// increasing order.
fn bounded_group(by_size: &[Candidate], geometric: bool, budget: Budget) -> Vec<usize> {
    let mut chosen = Vec::new();
    let mut total = PackStats::default();
    let mut heaviest = 0_u64;
    for &(stats, position) in by_size {
        let grown = total.with(stats);
        let heaviest_grown = heaviest.max(stats.records);
        if geometric && !chosen.is_empty() {
            if stats.size > total.size.saturating_mul(2) {
                break;
            }
            // Balanced in records too: a rewrite costs per record, so a pack
            // past `QUICK_REWRITE_RECORDS` (a large import's file records) is
            // rewritten only once the others hold half as many records, not
            // only half its size (a few wide Trees make small packs large on
            // disk). A pack that would unbalance the group is skipped, not the
            // end of it: packs of alternating densities still group.
            let others = grown.records - heaviest_grown;
            if heaviest_grown > QUICK_REWRITE_RECORDS && heaviest_grown > others.saturating_mul(2) {
                continue;
            }
        }
        if !grown.fits(budget) {
            if geometric {
                break;
            }
            continue;
        }
        total = grown;
        heaviest = heaviest_grown;
        chosen.push(position);
    }
    chosen.sort_unstable();
    chosen
}

impl NativeCas {
    /// This Store's in-batch consolidation budget.
    pub(crate) fn consolidation_budget(&self) -> Budget {
        match forced(&self.root).consolidation_budget {
            Some(bytes) => Budget {
                bytes,
                raw: bytes,
                records: u64::MAX,
            },
            None => Budget::IN_BATCH,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Budget, Candidate, Candidates, PackStats, bounded_group, geometric_group};

    const BATCH: Budget = Budget::IN_BATCH;

    fn pack(size: u64, records: u64, raw: u64, position: usize) -> Candidate {
        let stats = PackStats {
            size,
            records,
            blocks: 1,
            raw,
            rebuilt: 0,
            wide_trees: 0,
        };
        (stats, position)
    }

    /// Packs of one record that does not compress.
    fn packs(sizes: &[u64]) -> Vec<Candidate> {
        let mut packs: Vec<_> = sizes
            .iter()
            .enumerate()
            .map(|(position, size)| pack(*size, 1, *size, position))
            .collect();
        packs.sort_unstable();
        packs
    }

    fn batch_group(inline: &[Candidate], files: &[Candidate]) -> Vec<usize> {
        let candidates = Candidates {
            inline: inline.to_vec(),
            files: files.to_vec(),
        };
        candidates.batch_group(BATCH)
    }

    #[test]
    fn small_packs_merge_geometrically_and_a_lone_tiny_one_blocks_nothing() {
        // The tiny ones; 44 is more than twice their 12: it waits.
        assert_eq!(
            geometric_group(&packs(&[1220, 88, 44, 4, 4, 4, 44]), BATCH),
            vec![3, 4, 5]
        );
        // A lone 1 KiB pack below five of 100 KiB: those five merge.
        assert_eq!(
            geometric_group(&packs(&[1, 100, 100, 100, 100, 100]), BATCH),
            vec![1, 2, 3, 4, 5]
        );
        // Sizes too far apart: nothing.
        assert!(geometric_group(&packs(&[1, 10, 100, 1000]), BATCH).is_empty());
    }

    #[test]
    fn a_group_stays_within_half_the_reader_limits() {
        let half = crate::scm_v1::cas::pack::MAX_PACK_ENTRIES / 2;
        let packs = vec![
            pack(10, half - 1, 10, 0),
            pack(10, 2, 10, 1),
            pack(11, 1, 11, 2),
        ];
        // The first two would exceed the entries limit: the second and
        // third form the group.
        assert_eq!(geometric_group(&packs, BATCH), vec![1, 2]);
    }

    /// A rewrite costs per record: a batch rewrites at most
    /// `QUICK_REWRITE_RECORDS` records, and a geometric group rewrites a pack
    /// past them only once the others hold half its records. A pack of 99,000
    /// files waits beside packs of a few wide Trees, smaller or larger on disk.
    #[test]
    fn a_group_is_balanced_in_records_and_a_batch_rewrites_few() {
        let mib = 1024 * 1024;
        let import = pack(8 * mib, 99_000, 8 * mib, 0);
        // Tails smaller, then larger on disk than the import.
        let small = vec![pack(mib, 10, mib, 1), pack(mib, 10, mib, 2), import];
        assert_eq!(geometric_group(&small, Budget::MAINTENANCE), vec![1, 2]);
        let large = vec![import, pack(10 * mib, 200, 10 * mib, 1)];
        assert!(geometric_group(&large, Budget::MAINTENANCE).is_empty());
        // Small packs of few records, half its size on disk: still not.
        let half = vec![
            pack(3 * mib, 10, 3 * mib, 1),
            pack(3 * mib, 10, 3 * mib, 2),
            pack(3 * mib, 10, 3 * mib, 3),
            import,
        ];
        assert_eq!(geometric_group(&half, Budget::MAINTENANCE), vec![1, 2, 3]);
        // Alternating densities: stopping at the first imbalance found no
        // group; skipping it, the dense packs group, then the sparse ones join
        // a group they no longer unbalance.
        let alternating: Vec<_> = [20_000, 100, 20_000, 100, 20_000, 100]
            .into_iter()
            .enumerate()
            .map(|(position, records)| {
                let size = mib + position as u64 * mib / 10;
                pack(size, records, size, position)
            })
            .collect();
        assert_eq!(
            geometric_group(&alternating, Budget::MAINTENANCE),
            vec![0, 2, 3, 4, 5]
        );
        // Once the others hold half its records, maintenance takes it.
        let grown = vec![import, pack(10 * mib, 50_000, 10 * mib, 1)];
        assert_eq!(geometric_group(&grown, Budget::MAINTENANCE), vec![0, 1]);
        // A batch's own consolidation leaves it to maintenance.
        assert!(geometric_group(&grown, BATCH).is_empty());
        // Below the bound, records never hold a group back.
        let lopsided = vec![pack(mib, 1, mib, 0), pack(mib, 9_000, mib, 1)];
        assert_eq!(geometric_group(&lopsided, BATCH), vec![0, 1]);
        let few = vec![pack(mib, 9_000, mib, 0), pack(mib, 9_000, mib, 1)];
        assert!(geometric_group(&few, BATCH).is_empty());
        assert_eq!(geometric_group(&few, Budget::MAINTENANCE), vec![0, 1]);
    }

    /// Inline packs merge whatever records they hold: the inline limit bounds
    /// them, and nothing else would merge them.
    #[test]
    fn inline_packs_of_many_records_still_merge() {
        let inline: Vec<_> = (0..8)
            .map(|p| pack(64 * 1024, 9_000, 64 * 1024, p))
            .collect();
        assert_eq!(batch_group(&inline, &[]), (0..8).collect::<Vec<_>>());
    }

    /// With twice the trigger's pack files, a batch takes a group past the
    /// record bound: with no maintenance running, the pack count stays bounded.
    #[test]
    fn many_pack_files_lift_a_batch_record_bound() {
        let mib = 1024 * 1024;
        let files: Vec<_> = (0..12).map(|p| pack(mib, 10_000, mib, p)).collect();
        assert!(batch_group(&[], &files[..6]).is_empty());
        assert!(batch_group(&[], &files[..11]).is_empty());
        assert!(batch_group(&[], &files).len() >= 2);
    }

    #[test]
    fn an_inline_group_stays_within_the_byte_budget() {
        let mib = 1024 * 1024;
        // 40 + 40 MiB exceeds 64 MiB: the large tier waits, the small one
        // above it still merges.
        assert!(geometric_group(&packs(&[40 * mib, 40 * mib]), BATCH).is_empty());
        assert_eq!(
            geometric_group(&packs(&[40 * mib, 40 * mib, mib, mib, mib]), BATCH),
            vec![2, 3, 4]
        );
        // The group stops at the budget: 30 + 30 fits, the third does not.
        assert_eq!(
            geometric_group(&packs(&[30 * mib, 30 * mib, 30 * mib]), BATCH),
            vec![0, 1]
        );
        // Compressible content is bounded by what it decompresses to:
        // three 1 MiB packs of 100 MiB each exceed 256 MiB at the third.
        let compressible: Vec<_> = (0..3).map(|p| pack(mib, 1, 100 * mib, p)).collect();
        assert_eq!(geometric_group(&compressible, BATCH), vec![0, 1]);
    }

    #[test]
    fn an_inline_merge_stays_within_the_same_budgets() {
        let (kib, mib) = (1024, 1024 * 1024);
        // Eight inline packs of 64 KiB, each 64 MiB decompressed: four fit the
        // 256 MiB decompressed budget.
        let inline: Vec<_> = (0..8).map(|p| pack(64 * kib, 1, 64 * mib, p)).collect();
        assert_eq!(bounded_group(&inline, false, BATCH), vec![0, 1, 2, 3]);
        // The smallest pack alone over the decompressed budget is skipped: the
        // eight after it still merge.
        let mut blocked = vec![pack(kib, 1, 300 * mib, 0)];
        blocked.extend((1..9).map(|p| pack(2 * kib, 1, kib, p)));
        assert_eq!(
            bounded_group(&blocked, false, BATCH),
            (1..9).collect::<Vec<_>>()
        );
        // Without the geometric rule, sizes far apart still merge.
        let mixed = vec![pack(1, 1, 1, 0), pack(10, 1, 10, 1), pack(1000, 1, 1000, 2)];
        assert_eq!(bounded_group(&mixed, false, BATCH), vec![0, 1, 2]);
        assert_eq!(bounded_group(&mixed, true, BATCH), vec![0]);
    }

    /// The trigger asks for a group that fits, not a count of packs: six pack
    /// files above the budgets wait for maintenance instead of making every
    /// batch reopen the CAS to find nothing.
    #[test]
    fn a_consolidation_is_due_only_when_a_group_fits() {
        let mib = 1024 * 1024;
        // Six tiers of 40 MiB: no two fit 64 MiB.
        let large = packs(&[40 * mib; 6]);
        assert!(batch_group(&[], &large).is_empty());
        // Six small pack files: a group.
        let small = packs(&[mib; 6]);
        assert_eq!(batch_group(&[], &small).len(), 6);
        // Five are not enough, whatever their sizes.
        assert!(batch_group(&[], &packs(&[mib; 5])).is_empty());
        // Eight inline packs merge whatever the pack files.
        let inline: Vec<_> = (0..8).map(|p| pack(1024, 1, 1024, p)).collect();
        assert_eq!(batch_group(&inline, &large).len(), 8);
    }

    /// A clone or an import may bring more than `CLUSTER_MAX_RAW` in one pack.
    /// An explicit pass takes it for the wide Trees it shortens, else leaves it
    /// to the geometric groups, which would never take it for one small pack.
    #[test]
    fn an_explicit_pass_takes_a_large_pack_for_its_wide_trees() {
        let mib = 1024 * 1024;
        let whole_group = |wide_trees| {
            let (mut history, position) = pack(60 * mib, 25_000, 100 * mib, 1);
            history.wide_trees = wide_trees;
            let candidates = Candidates {
                inline: vec![pack(1024, 4, 1024, 0)],
                files: vec![(history, position)],
            };
            candidates.whole_group()
        };
        assert!(whole_group(5 * mib).is_empty());
        assert_eq!(whole_group(60 * mib), vec![0, 1]);
    }

    /// Beside a large pack that holds its deltas, a new pack is taken alone for
    /// its wide Trees, and for nothing else.
    #[test]
    fn an_explicit_pass_takes_one_pack_among_others_for_its_wide_trees() {
        let mib = 1024 * 1024;
        let whole_group = |wide_trees| {
            let (mut history, first) = pack(60 * mib, 25_000, 100 * mib, 0);
            history.wide_trees = 60 * mib;
            history.rebuilt = 500 * mib;
            let (mut new, second) = pack(mib, 40, 8 * mib, 1);
            new.wide_trees = wide_trees;
            let candidates = Candidates {
                inline: vec![],
                files: vec![(new, second), (history, first)],
            };
            candidates.whole_group()
        };
        assert_eq!(whole_group(7 * mib), vec![1]);
        assert!(whole_group(mib).is_empty());
    }
}
