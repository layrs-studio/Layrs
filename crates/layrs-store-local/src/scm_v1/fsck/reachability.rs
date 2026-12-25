//! What the rows and the history retain, and what nothing names any more.
use super::records::Number;
use super::scan::{RecordCheck, native};
use super::*;
use crate::scm_v1::cas::{FILE_KIND, digest_text, is_history_code, kind_code, kind_of_code};
use layrs_core::scm::TreeId;
use layrs_store::scm::{CanonicalObject, StoreObjectId, StoreObjectKind};

impl RecordCheck<'_, '_> {
    /// Walks from `roots`, the objects that rows retain, and from those that
    /// history names: every Operation's View and rewritten Steps, every
    /// observed Step.
    pub(super) fn compute_reachability(&mut self, mut roots: BTreeSet<Number>) -> Checked {
        for (source, target) in self.records.all_names() {
            let from_history = is_history_code(self.records.code(*source));
            let object = kind_of_code(self.records.code(*target)).is_some();
            if from_history && object && self.records.is_sound(*target) {
                roots.insert(*target);
            }
        }
        let mut reached = vec![false; self.records.len()];
        self.reach(roots.iter().copied().collect(), &mut reached);
        self.forget_unreached_trees(&reached)?;
        let named = self.files.iter().filter(|(_, named)| named.entries > 0);
        self.reach(named.map(|(file, _)| *file).collect(), &mut reached);

        let objects = self.records.all().filter(|number| {
            self.records.is_sound(*number) && kind_of_code(self.records.code(*number)).is_some()
        });
        let (reachable, unreachable): (Vec<Number>, Vec<Number>) =
            objects.partition(|number| reached[*number as usize]);
        let mut digests: Vec<[u8; 32]> = unreachable
            .iter()
            .map(|number| self.records.identity(*number).1)
            .collect();
        digests.sort_unstable();
        digests.truncate(self.context.max_findings);
        self.context.report.gc_reachability = GcReachability {
            roots: roots.len() as u64,
            reachable_objects: reachable.len() as u64,
            unreachable_count: unreachable.len() as u64,
            unreachable_objects: digests.iter().map(digest_text).collect(),
        };
        Ok(())
    }

    /// Marks every record that `pending` are or name, step by step.
    fn reach(&self, mut pending: Vec<Number>, reached: &mut [bool]) {
        while let Some(number) = pending.pop() {
            if self.records.is_sound(number) && !reached[number as usize] {
                reached[number as usize] = true;
                pending.extend(self.records.names(number));
            }
        }
    }

    /// Uncounts the entries of the Trees that were not reached: a File they
    /// alone name is not retained. They are few, so they are read again rather
    /// than every Tree's Files kept.
    fn forget_unreached_trees(&mut self, reached: &[bool]) -> Checked {
        let tree_code = kind_code(StoreObjectKind::Tree);
        for number in self.records.all() {
            let (code, digest) = self.records.identity(number);
            if code != tree_code || !self.records.is_sound(number) || reached[number as usize] {
                continue;
            }
            let id = StoreObjectId::Tree(TreeId::from_digest_bytes(&digest));
            let read = self.cas.read_registered(&self.catalog, &id);
            let CanonicalObject::Tree(tree) = read.map_err(native)? else {
                continue;
            };
            for file in tree
                .entries()
                .iter()
                .filter_map(|entry| entry.target().file_id())
            {
                let file = self.records.number((FILE_KIND, file.digest_bytes()));
                if let Some(named) = self.files.get_mut(&file) {
                    named.entries -= 1;
                }
            }
        }
        Ok(())
    }
}
