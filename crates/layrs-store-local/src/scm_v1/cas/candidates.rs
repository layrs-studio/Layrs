//! Which packs a consolidation writes again as one: when a group is due, and
//! what it may cost.
use super::pack;
use super::*;
use crate::scm_v1::forced::forced;

/// The most records a batch's own consolidation, or an explicit maintenance
/// pass's group of every pack, rewrites. A rewrite costs about 17 µs per record
/// here (each is read, checked and remapped: 1.6 s for a pack of 99,000 files,
/// inside a `step`), where git commits without repacking and `git gc` reuses
/// its packed objects (0.6 s there): a larger group waits for maintenance's
/// geometric groups, run detached after a batch, as git leaves a pack past
/// `gc.bigPackThreshold`.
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

/// The most bytes of packs one consolidation rewrites inline, under the
/// exclusive lock of the write that triggered it: readers and writers wait
/// seconds at most. Larger tiers are left as they are (an explicit maintenance
/// pass is future work); git's automatic gc runs detached for the same reason.
const INLINE_BUDGET_BYTES: u64 = 64 * 1024 * 1024;

/// The most decompressed bytes one inline consolidation reads, verifies and
/// recompresses: compressible content is bounded by the work it costs, not by
/// its size on disk.
const INLINE_RAW_BUDGET_BYTES: u64 = 256 * 1024 * 1024;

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
        bytes: INLINE_BUDGET_BYTES,
        raw: INLINE_RAW_BUDGET_BYTES,
        records: QUICK_REWRITE_RECORDS,
    };

    /// A maintenance pass, built outside the lock: only the reader's limits.
    pub(crate) const MAINTENANCE: Self = Self {
        bytes: u64::MAX,
        raw: u64::MAX,
        records: u64::MAX,
    };
}

impl RegisteredCatalog {
    /// Whether a consolidation would find a group once `added` (a pack the
    /// batch registered: inline or not, and its sizes) joins this catalog,
    /// decided without reopening anything. Inline packs do not count toward the
    /// file trigger: they are merged among themselves at
    /// `CONSOLIDATE_INLINE_AT` packs, so small batches do not consolidate every
    /// few, or at `CONSOLIDATE_INLINE_BYTES`. At `CONSOLIDATE_AT_PACKS` pack
    /// files, only when a group fits the budgets: larger tiers wait for
    /// maintenance, so a batch does not reopen the CAS to find nothing.
    pub(crate) fn consolidation_due(
        &self,
        added: Option<(bool, PackStats)>,
        budget: Budget,
    ) -> bool {
        // Counts and inline sizes first (no block is walked): the common batch
        // decides here.
        let (mut inline_count, mut inline_bytes, mut file_count) = (0_usize, 0_u64, 0_usize);
        for pack in &self.packs {
            if pack.pack.is_inline() {
                inline_count += 1;
                inline_bytes = inline_bytes.saturating_add(pack.pack.index.file_len);
            } else {
                file_count += 1;
            }
        }
        match added {
            Some((true, (size, ..))) => {
                inline_count += 1;
                inline_bytes = inline_bytes.saturating_add(size);
            }
            Some((false, _)) => file_count += 1,
            None => {}
        }
        if inline_count < CONSOLIDATE_INLINE_AT
            && inline_bytes < CONSOLIDATE_INLINE_BYTES
            && file_count < CONSOLIDATE_AT_PACKS
        {
            return false;
        }
        let mut inline = self.by_size(&[], true);
        let mut files = self.by_size(&[], false);
        if let Some((is_inline, (size, records, blocks, raw))) = added {
            let list = if is_inline { &mut inline } else { &mut files };
            list.push((size, records, blocks, raw, usize::MAX));
            list.sort_unstable();
        }
        let file_count = files.len();
        candidates_among(&inline, &files, file_count, budget).len() >= 2
    }

    /// The packs to consolidate now, positions in increasing order, leaving out
    /// `excluded`; empty when none is due. At `CONSOLIDATE_INLINE_AT` inline
    /// packs, as many of them as fit the budgets, smallest first. Else, at
    /// `CONSOLIDATE_AT_PACKS` pack files, a geometric group of files, as git's:
    /// the smallest while each next one is at most twice their total, so a
    /// large pack is rewritten only once the small ones have grown to its size.
    /// Only sound packs: a damaged one keeps its row and bitmaps as they are,
    /// and does not stop the others.
    pub(crate) fn consolidation_candidates(
        &self,
        excluded: &[usize],
        budget: Budget,
    ) -> Vec<usize> {
        let files = self.packs.len()
            - self
                .packs
                .iter()
                .filter(|pack| pack.pack.is_inline())
                .count();
        candidates_among(
            &self.by_size(excluded, true),
            &self.by_size(excluded, false),
            files,
            budget,
        )
    }

    /// Whether there are at least `CONSOLIDATE_AT_PACKS` pack files (a
    /// count, no block walked).
    pub(crate) fn many_pack_files(&self, added: Option<(bool, PackStats)>) -> bool {
        let added = usize::from(matches!(added, Some((false, _))));
        self.packs
            .iter()
            .filter(|pack| !pack.pack.is_inline())
            .count()
            + added
            >= CONSOLIDATE_AT_PACKS
    }

    /// Whether, leaving out `excluded` and with the pack a batch just `added`
    /// (not in this catalog yet), at least `CONSOLIDATE_AT_PACKS` pack files
    /// remain among which a maintenance group exists: what a batch's own
    /// consolidation could not write.
    pub(crate) fn maintenance_due(
        &self,
        excluded: &[usize],
        added: Option<(bool, PackStats)>,
    ) -> bool {
        let mut files = self.by_size(excluded, false);
        if let Some((false, (size, records, blocks, raw))) = added {
            files.push((size, records, blocks, raw, usize::MAX));
            files.sort_unstable();
        }
        files.len() >= CONSOLIDATE_AT_PACKS
            && consolidation_group(&files, Budget::MAINTENANCE).len() >= 2
    }

    /// The pack files a maintenance pass consolidates: a geometric group of at
    /// least two, within half the reader's limits only, leaving out `excluded`;
    /// empty when none.
    pub(crate) fn maintenance_candidates(&self, excluded: &[usize]) -> Vec<usize> {
        consolidation_group(&self.by_size(excluded, false), Budget::MAINTENANCE)
    }

    /// The packs an explicit `layrs maintenance` consolidates into one, as `git
    /// gc` repacks all into one: every pack, inline or not, leaving out
    /// `excluded`, smallest first while they hold at most
    /// `QUICK_REWRITE_RECORDS` records and their decompressed total stays
    /// within `CLUSTER_MAX_RAW` and half the reader's limits; a pack past them
    /// is left as it is, to the geometric groups. Positions in increasing
    /// order; empty when fewer than two.
    pub(crate) fn whole_candidates(&self, excluded: &[usize]) -> Vec<usize> {
        let mut all = self.by_size(excluded, false);
        all.extend(self.by_size(excluded, true));
        // Outside the Store lock, where the Trees to rebuild need no bound: only
        // what the packs hold counts.
        for (_, _, _, raw, position) in &mut all {
            *raw = self.packs[*position].pack.index.raw_len();
        }
        all.sort_unstable();
        let group = bounded_group(
            &all,
            false,
            Budget {
                bytes: u64::MAX,
                raw: CLUSTER_MAX_RAW,
                records: QUICK_REWRITE_RECORDS,
            },
        );
        if group.len() >= 2 { group } else { Vec::new() }
    }

    /// (size, records, blocks, decompressed bytes, position) of the inline
    /// packs, or of the pack files, leaving out `excluded`; smallest first.
    fn by_size(&self, excluded: &[usize], inline: bool) -> Vec<(u64, u64, u64, u64, usize)> {
        let mut by_size: Vec<(u64, u64, u64, u64, usize)> = self
            .packs
            .iter()
            .enumerate()
            .filter(|(position, pack)| {
                pack.pack.is_inline() == inline && !excluded.contains(position)
            })
            .map(|(position, registered)| {
                let (size, records, blocks, raw) = pack_stats(&registered.pack.index);
                (size, records, blocks, raw, position)
            })
            .collect();
        by_size.sort_unstable();
        by_size
    }
}

/// A pack's size on disk, records, blocks and decompressed bytes, those of the
/// Trees rebuilt from its deltas included: what the consolidation budgets count.
pub(crate) type PackStats = (u64, u64, u64, u64);

pub(super) fn pack_stats(index: &pack::PackIndex) -> PackStats {
    (
        index.file_len,
        (index.explicit_count() + index.files.len()) as u64,
        index.blocks.len() as u64,
        index.raw_len().saturating_add(index.rebuilt_len()),
    )
}

/// `budget` without its record bound once `file_count` pack files are
/// registered, twice the trigger: when no maintenance runs (disabled, or a
/// library applying batches without the CLI), a batch still keeps the pack
/// count bounded.
fn lifted_past_many(budget: Budget, file_count: usize) -> Budget {
    if file_count >= 2 * CONSOLIDATE_AT_PACKS {
        Budget {
            records: u64::MAX,
            ..budget
        }
    } else {
        budget
    }
}

/// The packs to consolidate among the inline packs and the pack files (each
/// smallest first, as `by_size` lists them; `file_count` pack files are
/// registered): at `CONSOLIDATE_INLINE_AT` inline packs or
/// `CONSOLIDATE_INLINE_BYTES`, as many of them as fit the budgets; else, at
/// `CONSOLIDATE_AT_PACKS` pack files, a geometric group of files. Inline packs
/// never join pack files (they wait for their own merge). Empty when none is
/// due within `budget`.
fn candidates_among(
    inline: &[(u64, u64, u64, u64, usize)],
    files: &[(u64, u64, u64, u64, usize)],
    file_count: usize,
    budget: Budget,
) -> Vec<usize> {
    // Only the pack files a group may take count (skipped ones do not).
    let budget = lifted_past_many(budget, files.len());
    let inline_bytes = inline
        .iter()
        .fold(0_u64, |total, pack| total.saturating_add(pack.0));
    if inline.len() >= CONSOLIDATE_INLINE_AT || inline_bytes >= CONSOLIDATE_INLINE_BYTES {
        // Inline packs are bounded by the inline limit, and only a batch merges
        // them: no record bound, or packs of many small records would never
        // merge.
        let budget = Budget {
            records: u64::MAX,
            ..budget
        };
        let group = bounded_group(inline, false, budget);
        if group.len() >= 2 {
            return group;
        }
    }
    if file_count < CONSOLIDATE_AT_PACKS {
        return Vec::new();
    }
    consolidation_group(files, budget)
}

/// The packs to consolidate among `by_size` (size, records, blocks,
/// decompressed bytes, position; smallest first): from each size tier in turn
/// (a lone small pack must not block the tiers above it), the first group of at
/// least two, each next pack at most twice the group's total, within half the
/// reader's limits for one pack and the inline budgets (on disk and
/// decompressed). Positions in increasing order.
fn consolidation_group(by_size: &[(u64, u64, u64, u64, usize)], budget: Budget) -> Vec<usize> {
    for start in 0..by_size.len() {
        let chosen = bounded_group(&by_size[start..], true, budget);
        if chosen.len() >= 2 {
            return chosen;
        }
    }
    Vec::new()
}

/// The packs taken from `by_size` (smallest first) while the group stays within
/// the inline budgets (on disk and decompressed) and half the reader's limits
/// for one pack, and, `geometric`, while each next pack is at most twice the
/// group's total and no pack past `QUICK_REWRITE_RECORDS` holds more than twice
/// the records of the others. Without the geometric rule a pack that does not
/// fit is skipped, so one oversized pack never blocks the others. Positions in
/// increasing order.
fn bounded_group(
    by_size: &[(u64, u64, u64, u64, usize)],
    geometric: bool,
    budget: Budget,
) -> Vec<usize> {
    let mut chosen = Vec::new();
    let (mut total, mut records, mut blocks, mut raw) = (0_u64, 0_u64, 0_u64, 0_u64);
    let mut heaviest = 0_u64;
    for &(size, pack_records, pack_blocks, pack_raw, position) in by_size {
        if geometric && !chosen.is_empty() && size > total.saturating_mul(2) {
            break;
        }
        if geometric && !chosen.is_empty() {
            // Balanced in records too: a rewrite costs per record, so a pack
            // past `QUICK_REWRITE_RECORDS` (a large import's file records) is
            // rewritten only once the others hold half as many records, not
            // only half its size (a few wide Trees make small packs large on
            // disk). A pack that would unbalance the group is skipped, not the
            // end of it: packs of alternating densities still group.
            let heaviest = heaviest.max(pack_records);
            let others = records + pack_records - heaviest;
            if heaviest > QUICK_REWRITE_RECORDS && heaviest > others.saturating_mul(2) {
                continue;
            }
        }
        // Within the inline budgets, and half the reader's limits for one
        // pack so the new pack always loads.
        let fits = total.saturating_add(size) <= budget.bytes
            && raw.saturating_add(pack_raw) <= budget.raw
            && records + pack_records <= (pack::MAX_PACK_ENTRIES / 2).min(budget.records)
            && blocks + pack_blocks <= pack::MAX_PACK_BLOCKS / 2;
        if !fits {
            if geometric {
                break;
            }
            continue;
        }
        total = total.saturating_add(size);
        raw = raw.saturating_add(pack_raw);
        records += pack_records;
        heaviest = heaviest.max(pack_records);
        blocks += pack_blocks;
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
mod consolidation_tests {
    use super::{Budget, bounded_group, candidates_among, consolidation_group};

    const BATCH: Budget = Budget::IN_BATCH;

    pub(super) fn packs(sizes: &[u64]) -> Vec<(u64, u64, u64, u64, usize)> {
        let mut packs: Vec<_> = sizes
            .iter()
            .enumerate()
            .map(|(position, size)| (*size, 1, 1, *size, position))
            .collect();
        packs.sort_unstable();
        packs
    }

    #[test]
    fn small_packs_merge_geometrically_and_a_lone_tiny_one_blocks_nothing() {
        // The tiny ones; 44 is more than twice their 12: it waits.
        assert_eq!(
            consolidation_group(&packs(&[1220, 88, 44, 4, 4, 4, 44]), BATCH),
            vec![3, 4, 5]
        );
        // A lone 1 KiB pack below five of 100 KiB: those five merge.
        assert_eq!(
            consolidation_group(&packs(&[1, 100, 100, 100, 100, 100]), BATCH),
            vec![1, 2, 3, 4, 5]
        );
        // Sizes too far apart: nothing.
        assert!(consolidation_group(&packs(&[1, 10, 100, 1000]), BATCH).is_empty());
    }

    #[test]
    fn a_group_stays_within_half_the_reader_limits() {
        let half = crate::scm_v1::cas::pack::MAX_PACK_ENTRIES / 2;
        let packs = vec![
            (10, half - 1, 1, 10, 0),
            (10, 2, 1, 10, 1),
            (11, 1, 1, 11, 2),
        ];
        // The first two would exceed the entries limit: the second and
        // third form the group.
        assert_eq!(consolidation_group(&packs, BATCH), vec![1, 2]);
    }

    /// A rewrite costs per record: a batch rewrites at most
    /// `QUICK_REWRITE_RECORDS` records, and a geometric group rewrites a pack
    /// past them only once the others hold half its records. A pack of 99,000
    /// files waits beside packs of a few wide Trees, smaller or larger on disk.
    #[test]
    fn a_group_is_balanced_in_records_and_a_batch_rewrites_few() {
        let mib = 1024 * 1024;
        let import = (8 * mib, 99_000, 1, 8 * mib, 0);
        // Tails smaller, then larger on disk than the import.
        let small = vec![(mib, 10, 1, mib, 1), (mib, 10, 1, mib, 2), import];
        assert_eq!(consolidation_group(&small, Budget::MAINTENANCE), vec![1, 2]);
        let large = vec![import, (10 * mib, 200, 1, 10 * mib, 1)];
        assert!(consolidation_group(&large, Budget::MAINTENANCE).is_empty());
        // Small packs of few records, half its size on disk: still not.
        let half = vec![
            (3 * mib, 10, 1, 3 * mib, 1),
            (3 * mib, 10, 1, 3 * mib, 2),
            (3 * mib, 10, 1, 3 * mib, 3),
            import,
        ];
        assert_eq!(
            consolidation_group(&half, Budget::MAINTENANCE),
            vec![1, 2, 3]
        );
        // Alternating densities: stopping at the first imbalance found no
        // group; skipping it, the dense packs group, then the sparse ones join
        // a group they no longer unbalance.
        let alternating: Vec<_> = [20_000, 100, 20_000, 100, 20_000, 100]
            .into_iter()
            .enumerate()
            .map(|(position, records)| {
                let size = mib + position as u64 * mib / 10;
                (size, records, 1, size, position)
            })
            .collect();
        assert_eq!(
            consolidation_group(&alternating, Budget::MAINTENANCE),
            vec![0, 2, 3, 4, 5]
        );
        // Once the others hold half its records, maintenance takes it.
        let grown = vec![import, (10 * mib, 50_000, 1, 10 * mib, 1)];
        assert_eq!(consolidation_group(&grown, Budget::MAINTENANCE), vec![0, 1]);
        // A batch's own consolidation leaves it to maintenance.
        assert!(consolidation_group(&grown, BATCH).is_empty());
        // Below the bound, records never hold a group back.
        let lopsided = vec![(mib, 1, 1, mib, 0), (mib, 9_000, 1, mib, 1)];
        assert_eq!(consolidation_group(&lopsided, BATCH), vec![0, 1]);
        let few = vec![(mib, 9_000, 1, mib, 0), (mib, 9_000, 1, mib, 1)];
        assert!(consolidation_group(&few, BATCH).is_empty());
        assert_eq!(consolidation_group(&few, Budget::MAINTENANCE), vec![0, 1]);
    }

    /// Inline packs merge whatever records they hold: the inline limit bounds
    /// them, and nothing else would merge them.
    #[test]
    fn inline_packs_of_many_records_still_merge() {
        let inline: Vec<_> = (0..8)
            .map(|p| (64 * 1024, 9_000, 1, 64 * 1024, p))
            .collect();
        assert_eq!(
            candidates_among(&inline, &[], 0, BATCH),
            (0..8).collect::<Vec<_>>()
        );
    }

    /// With twice the trigger's pack files, a batch takes a group past the
    /// record bound: with no maintenance running, the pack count stays bounded.
    #[test]
    fn many_pack_files_lift_a_batch_record_bound() {
        let mib = 1024 * 1024;
        let files: Vec<_> = (0..12).map(|p| (mib, 10_000, 1, mib, p)).collect();
        assert!(candidates_among(&[], &files[..6], 6, BATCH).is_empty());
        assert!(candidates_among(&[], &files[..11], 11, BATCH).is_empty());
        assert!(candidates_among(&[], &files, 12, BATCH).len() >= 2);
    }

    #[test]
    fn an_inline_group_stays_within_the_byte_budget() {
        let mib = 1024 * 1024;
        // 40 + 40 MiB exceeds 64 MiB: the large tier waits, the small one
        // above it still merges.
        assert!(consolidation_group(&packs(&[40 * mib, 40 * mib]), BATCH).is_empty());
        assert_eq!(
            consolidation_group(&packs(&[40 * mib, 40 * mib, mib, mib, mib]), BATCH),
            vec![2, 3, 4]
        );
        // The group stops at the budget: 30 + 30 fits, the third does not.
        assert_eq!(
            consolidation_group(&packs(&[30 * mib, 30 * mib, 30 * mib]), BATCH),
            vec![0, 1]
        );
        // Compressible content is bounded by what it decompresses to:
        // three 1 MiB packs of 100 MiB each exceed 256 MiB at the third.
        let compressible: Vec<_> = (0..3).map(|p| (mib, 1, 1, 100 * mib, p)).collect();
        assert_eq!(consolidation_group(&compressible, BATCH), vec![0, 1]);
    }

    #[test]
    fn an_inline_merge_stays_within_the_same_budgets() {
        let (kib, mib) = (1024, 1024 * 1024);
        // Eight inline packs of 64 KiB, each 64 MiB decompressed: four fit the
        // 256 MiB decompressed budget.
        let inline: Vec<_> = (0..8).map(|p| (64 * kib, 1, 1, 64 * mib, p)).collect();
        assert_eq!(bounded_group(&inline, false, BATCH), vec![0, 1, 2, 3]);
        // The smallest pack alone over the decompressed budget is skipped: the
        // eight after it still merge.
        let mut blocked = vec![(kib, 1, 1, 300 * mib, 0)];
        blocked.extend((1..9).map(|p| (2 * kib, 1, 1, kib, p)));
        assert_eq!(
            bounded_group(&blocked, false, BATCH),
            (1..9).collect::<Vec<_>>()
        );
        // Without the geometric rule, sizes far apart still merge.
        let mixed = vec![(1, 1, 1, 1, 0), (10, 1, 1, 10, 1), (1000, 1, 1, 1000, 2)];
        assert_eq!(bounded_group(&mixed, false, BATCH), vec![0, 1, 2]);
        assert_eq!(bounded_group(&mixed, true, BATCH), vec![0]);
    }

    /// The trigger asks for a group that fits, not a count of packs: six pack
    /// files above the budgets wait for maintenance instead of making every
    /// batch reopen the CAS to find nothing.
    #[test]
    fn a_consolidation_is_due_only_when_a_group_fits() {
        let mib = 1024 * 1024;
        let files = |sizes: &[u64]| -> Vec<(u64, u64, u64, u64, usize)> {
            sizes
                .iter()
                .enumerate()
                .map(|(position, size)| (*size, 1, 1, *size, position))
                .collect()
        };
        let none: Vec<(u64, u64, u64, u64, usize)> = Vec::new();
        // Six tiers of 40 MiB: no two fit 64 MiB.
        let large = files(&[40 * mib; 6]);
        assert!(candidates_among(&none, &large, 6, BATCH).is_empty());
        // Six small pack files: a group.
        let small = files(&[mib; 6]);
        assert_eq!(candidates_among(&none, &small, 6, BATCH).len(), 6);
        // Five are not enough, whatever their sizes.
        assert!(candidates_among(&none, &files(&[mib; 5]), 5, BATCH).is_empty());
        // Eight inline packs merge whatever the pack files.
        let inline: Vec<_> = (0..8).map(|p| (1024, 1, 1, 1024, p)).collect();
        assert_eq!(candidates_among(&inline, &large, 6, BATCH).len(), 8);
    }
}
