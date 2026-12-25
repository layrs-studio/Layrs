//! What a checkout write changes, by path, and the checks made before it
//! touches the folder.
use super::*;

/// A projection's contents by path, searched in place: its paths, sorted
/// and unique, beside their contents. A map of every path would cost a
/// transition of 99,000 files two tree builds.
#[derive(Default)]
pub(super) struct ByPath<'a> {
    paths: Vec<&'a str>,
    contents: Vec<&'a CheckoutProjectionContent>,
}

impl<'a> ByPath<'a> {
    /// `entries` by path, sorted here when they are not. A path given twice is
    /// refused.
    fn new(entries: &'a [CheckoutProjectionEntry]) -> io::Result<Self> {
        Self::from_pairs(
            entries
                .iter()
                .map(|entry| (entry.path.as_str(), &entry.content)),
        )
    }

    pub fn from_pairs(
        pairs: impl IntoIterator<Item = (&'a str, &'a CheckoutProjectionContent)>,
    ) -> io::Result<Self> {
        let mut pairs: Vec<_> = pairs.into_iter().collect();
        if !pairs.windows(2).all(|pair| pair[0].0 < pair[1].0) {
            pairs.sort_by(|left, right| left.0.cmp(right.0));
            if pairs.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return Err(error("a checkout projection holds a path twice"));
            }
        }
        let (paths, contents) = pairs.into_iter().unzip();
        Ok(Self { paths, contents })
    }

    pub fn get(&self, path: &str) -> Option<&'a CheckoutProjectionContent> {
        let index = self.paths.binary_search(&path).ok()?;
        Some(self.contents[index])
    }

    pub fn contains(&self, path: &str) -> bool {
        self.paths.binary_search(&path).is_ok()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// The paths under `folder`, in order.
    pub fn below(&self, folder: &str) -> impl Iterator<Item = &'a str> {
        let prefix = format!("{folder}/");
        let start = self.paths.partition_point(|path| *path < prefix.as_str());
        self.paths[start..]
            .iter()
            .copied()
            .take_while(move |path| path.starts_with(&prefix))
    }

    /// Every path whose content differs between `self` and `other` (absent
    /// on one side included), sorted: one merge of both.
    fn changed_paths(&self, other: &Self) -> Vec<&'a str> {
        use std::cmp::Ordering;
        let mut changed = Vec::new();
        let (mut left, mut right) = (0, 0);
        while left < self.paths.len() || right < other.paths.len() {
            let order = match (self.paths.get(left), other.paths.get(right)) {
                (Some(old), Some(new)) => old.cmp(new),
                (Some(_), None) => Ordering::Less,
                _ => Ordering::Greater,
            };
            match order {
                Ordering::Less => changed.push(self.paths[left]),
                Ordering::Greater => changed.push(other.paths[right]),
                Ordering::Equal if self.contents[left] != other.contents[right] => {
                    changed.push(self.paths[left]);
                }
                Ordering::Equal => {}
            }
            left += usize::from(order != Ordering::Greater);
            right += usize::from(order != Ordering::Less);
        }
        changed
    }
}

/// A checkout's projections before and after a write.
pub(super) struct Change<'a> {
    pub before: &'a [CheckoutProjectionEntry],
    pub after: &'a [CheckoutProjectionEntry],
    /// The Tree of `after`.
    pub projection: TreeId,
    pub prior: ByPath<'a>,
    pub next: ByPath<'a>,
    /// Every path that differs, sorted.
    pub paths: Vec<&'a str>,
    /// The two names of each file that the write renames only by their case,
    /// where the checkout opens both as one file; each by the other.
    respelled: BTreeMap<&'a str, &'a str>,
}

impl<'a> Change<'a> {
    /// Refuses a path that this platform cannot hold, on either side.
    pub fn new(
        before: &'a [CheckoutProjectionEntry],
        after: &'a [CheckoutProjectionEntry],
    ) -> io::Result<Self> {
        checkout::projection_tree_id(before)?;
        let projection = checkout::projection_tree_id(after)?;
        let (prior, next) = (ByPath::new(before)?, ByPath::new(after)?);
        let paths = prior.changed_paths(&next);
        Ok(Self {
            before,
            after,
            projection,
            prior,
            next,
            paths,
            respelled: BTreeMap::new(),
        })
    }

    pub fn contains(&self, path: &str) -> bool {
        self.paths.binary_search(&path).is_ok()
    }

    /// The changed paths that hold a leaf before the write.
    pub fn old_leaves(&self) -> impl Iterator<Item = &'a str> {
        self.paths
            .iter()
            .copied()
            .filter(|path| self.prior.contains(path))
    }

    /// The changed paths that hold a leaf after the write.
    pub fn new_leaves(&self) -> impl Iterator<Item = &'a str> {
        self.paths
            .iter()
            .copied()
            .filter(|path| self.next.contains(path))
    }

    /// The changed paths that hold a leaf before the write and none after.
    pub fn removed_leaves(&self) -> impl Iterator<Item = &'a str> {
        self.old_leaves().filter(|path| !self.next.contains(path))
    }

    /// What the file that `path` opens holds before the write.
    fn before_at(&self, path: &str) -> Option<&'a CheckoutProjectionContent> {
        let other = || self.prior.get(self.respelled.get(path)?);
        self.prior.get(path).or_else(other)
    }

    /// What the file that `path` opens holds after the write.
    pub fn after_at(&self, path: &str) -> Option<&'a CheckoutProjectionContent> {
        let other = || self.next.get(self.respelled.get(path)?);
        self.next.get(path).or_else(other)
    }

    /// Whether the write is small enough to hold the exclusive Store from its
    /// journal to its metadata commit.
    pub fn fits_held_session(&self) -> bool {
        fits_held_session(&self.paths, &self.prior, &self.next)
    }

    /// Refuses a content that this platform cannot write exactly.
    pub fn check_writable(&self) -> io::Result<()> {
        for path in &self.paths {
            let contents = [self.prior.get(path), self.next.get(path)];
            for content in contents.into_iter().flatten() {
                if let CheckoutProjectionContent::Symlink { target } = content {
                    check_symlink(target)?;
                }
            }
            if cfg!(windows)
                && matches!(
                    self.next.get(path),
                    Some(CheckoutProjectionContent::File {
                        executable: true,
                        ..
                    })
                )
            {
                return Err(error(
                    "executable bit cannot be materialized on this platform",
                ));
            }
        }
        Ok(())
    }

    /// Refuses a checkout that does not hold what this write may replace. Only
    /// the paths it touches are checked, like a git checkout: every original
    /// still has its exact old content (each is proven again when it is moved)
    /// and every new leaf is free. Any other path is never written: an edit
    /// there stays a working change.
    ///
    /// A `fast_forward` may finish an earlier run that stopped part way: what
    /// that one did at a path is no local change. A new content that is there
    /// already is left out of the write.
    pub fn check_applicable(
        &mut self,
        checkout: &PinnedDirectory,
        root: &Path,
        fast_forward: bool,
    ) -> io::Result<()> {
        let added = self.new_leaves().filter(|path| !self.prior.contains(path));
        for (new, old) in respelled(self.removed_leaves(), added) {
            if leaves::same_file(checkout, new, old)? {
                self.respelled.extend([(new, old), (old, new)]);
            }
        }
        let mut written = Vec::new();
        let mut edited = Vec::new();
        for path in &self.paths {
            let current = leaves::current(checkout, path)?;
            let holds =
                |content| leaves::matches_content(current.as_ref(), content, &mut || Ok(()));
            let (original, new) = (self.before_at(path), self.after_at(path));
            if holds(original)? && (original.is_some() || self.is_free(root, path)?) {
                continue;
            }
            if !fast_forward || !holds(new)? {
                edited.push(*path);
            } else if new.is_some() {
                written.push(*path);
            }
        }
        if !edited.is_empty() {
            let untracked = edited.iter().any(|path| self.before_at(path).is_none());
            return Err(would_overwrite(&edited, untracked));
        }
        self.paths
            .retain(|path| written.binary_search(path).is_err());
        Ok(())
    }

    /// Whether a new leaf may be created at `path`: it takes the place of
    /// nothing, of an empty directory, or of one whose tracked content this
    /// write removes; every ancestor there is is a directory, or a tracked file
    /// this write removes.
    fn is_free(&self, root: &Path, path: &str) -> io::Result<bool> {
        if let Ok(metadata) = fs::symlink_metadata(root.join(path)) {
            if !metadata.is_dir() {
                return Ok(false);
            }
            if self.prior.below(path).next().is_some() {
                self.check_only_removed_below(root, path)?;
            } else if fs::read_dir(root.join(path))?.next().is_some() {
                return Ok(false);
            }
        }
        Ok(path.match_indices('/').all(|(end, _)| {
            let ancestor = &path[..end];
            fs::symlink_metadata(root.join(ancestor)).map_or(true, |found| {
                found.is_dir() || self.prior.contains(ancestor)
            })
        }))
    }

    /// Refuses a directory that a new leaf replaces when it holds an entry that
    /// this write does not remove, an empty untracked folder included: refused
    /// now, as git does, not once the originals have moved.
    fn check_only_removed_below(&self, root: &Path, directory: &str) -> io::Result<()> {
        let mut pending = vec![directory.to_owned()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(root.join(&folder))? {
                let entry = entry?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| error("checkout filename is not UTF-8"))?;
                let path = format!("{folder}/{name}");
                let is_folder = entry.file_type()?.is_dir();
                let removed = if is_folder {
                    self.prior.below(&path).any(|path| self.contains(path))
                } else {
                    self.prior.contains(&path) && self.contains(&path)
                };
                if !removed {
                    return Err(error(format!(
                        "untracked files in {directory} would be removed by this operation: move them first"
                    )));
                }
                if is_folder {
                    pending.push(path);
                }
            }
        }
        Ok(())
    }
}

/// Whether the volumes of this platform open a name whatever its case.
const CASELESS: bool = cfg!(windows);

/// Each path of `new` that differs from one of `old` only by its case, with that
/// one: a caseless volume opens most of them as the same file. None elsewhere.
pub(super) fn respelled<'a>(
    old: impl Iterator<Item = &'a str>,
    new: impl Iterator<Item = &'a str>,
) -> Vec<(&'a str, &'a str)> {
    if CASELESS {
        same_but_for_case(old, new)
    } else {
        Vec::new()
    }
}

fn same_but_for_case<'a>(
    old: impl Iterator<Item = &'a str>,
    new: impl Iterator<Item = &'a str>,
) -> Vec<(&'a str, &'a str)> {
    let old: BTreeMap<String, &str> = old.map(|path| (path.to_uppercase(), path)).collect();
    new.filter_map(|path| Some((path, *old.get(&path.to_uppercase())?)))
        .collect()
}

/// The folders that the `removed` leaves were in and that none of `kept` is in.
pub(super) fn left_folders<'a>(
    removed: impl Iterator<Item = &'a str>,
    kept: &ByPath<'_>,
) -> BTreeSet<&'a str> {
    let mut left: BTreeSet<&str> = removed.flat_map(folders).collect();
    left.retain(|folder| kept.below(folder).next().is_none());
    left
}

/// Those of them that the `added` leaves make again under a name that differs
/// only by its case. Removed first once empty, or they keep the old one.
pub(super) fn respelled_folders<'a>(
    removed: impl Iterator<Item = &'a str>,
    kept: &ByPath<'_>,
    added: impl Iterator<Item = &'a str>,
) -> BTreeSet<&'a str> {
    if !CASELESS {
        return BTreeSet::new();
    }
    let left = left_folders(removed, kept);
    respelled(left.into_iter(), added.flat_map(folders))
        .into_iter()
        .map(|(_, old)| old)
        .collect()
}

fn folders(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(end, _)| &path[..end])
}

/// `untracked` when a file that no Step holds is among them: a capture takes it
/// only if it is not ignored.
fn would_overwrite(edited: &[&str], untracked: bool) -> io::Error {
    const NAMED: usize = 5;
    let mut names = edited[..edited.len().min(NAMED)].join(", ");
    if edited.len() > NAMED {
        names.push_str(&format!(" and {} more", edited.len() - NAMED));
    }
    let ignored = if untracked {
        ", and move an ignored file elsewhere"
    } else {
        ""
    };
    error(format!(
        "local changes to paths this operation writes would be overwritten: {names}. \
         {KEEP_THEM}{ignored}"
    ))
}

fn check_symlink(target: &str) -> io::Result<()> {
    if cfg!(not(target_os = "linux")) {
        return Err(error(
            "symlink materialization requires Linux pinned-link primitives",
        ));
    }
    if target.is_empty() || target.len() > 4095 || target.contains('\0') {
        return Err(error("symlink target cannot be materialized exactly"));
    }
    Ok(())
}

/// Paths a held session may cover.
const HELD_MAX_PATHS: usize = 64;
/// Bytes (originals and new files together) a held session may cover.
const HELD_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// At most `HELD_MAX_PATHS` paths, regular files only, no file replaced by a
/// directory or the reverse, and at most `HELD_MAX_BYTES`.
fn fits_held_session(paths: &[&str], prior: &ByPath<'_>, next: &ByPath<'_>) -> bool {
    if paths.is_empty() || paths.len() > HELD_MAX_PATHS {
        return false;
    }
    let mut bytes = 0u64;
    for path in paths {
        for content in [prior.get(path), next.get(path)].into_iter().flatten() {
            let CheckoutProjectionContent::File { byte_length, .. } = content else {
                return false;
            };
            bytes = bytes.saturating_add(*byte_length);
        }
        let below_a_leaf = path.match_indices('/').any(|(at, _)| {
            let ancestor = &path[..at];
            prior.contains(ancestor) || next.contains(ancestor)
        });
        if below_a_leaf {
            return false;
        }
    }
    bytes <= HELD_MAX_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::FileId;

    fn file(length: u64) -> CheckoutProjectionContent {
        CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(&length.to_le_bytes()),
            byte_length: length,
            executable: false,
        }
    }

    #[test]
    fn a_rename_by_case_is_paired_with_its_old_name() {
        let (old, new) = (["Docs/a", "Gone"], ["docs/A", "new"]);
        let pairs = same_but_for_case(old.into_iter(), new.into_iter());
        assert_eq!(pairs, [("docs/A", "Docs/a")]);
    }

    /// Past any bound, or when a file and a directory trade places, a write
    /// takes the lease path.
    #[test]
    fn a_held_session_is_bounded() {
        let names: Vec<String> = (0..65).map(|n| format!("f{n:02}")).collect();
        let small = file(10);
        let paths = |count: usize| {
            names[..count]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        };
        let map = |count: usize, content: &'static CheckoutProjectionContent| {
            ByPath::from_pairs(names[..count].iter().map(|name| (name.as_str(), content))).unwrap()
        };
        let small: &'static CheckoutProjectionContent = Box::leak(Box::new(small));
        assert!(fits_held_session(
            &paths(64),
            &map(64, small),
            &map(64, small)
        ));
        assert!(!fits_held_session(
            &paths(65),
            &map(65, small),
            &map(65, small)
        ));
        assert!(!fits_held_session(
            &[],
            &ByPath::default(),
            &ByPath::default()
        ));
        // 16 MiB together is in; one byte more is out.
        let half: &'static CheckoutProjectionContent = Box::leak(Box::new(file(8 * 1024 * 1024)));
        let over: &'static CheckoutProjectionContent =
            Box::leak(Box::new(file(8 * 1024 * 1024 + 1)));
        assert!(fits_held_session(&paths(1), &map(1, half), &map(1, half)));
        assert!(!fits_held_session(&paths(1), &map(1, half), &map(1, over)));
        // A file replaced by a directory (or the reverse) is out.
        let prior = ByPath::from_pairs([("d", small)]).unwrap();
        let next = ByPath::from_pairs([("d/a", small)]).unwrap();
        assert!(!fits_held_session(&["d", "d/a"], &prior, &next));
        // A symlink is out.
        let link: &'static CheckoutProjectionContent =
            Box::leak(Box::new(CheckoutProjectionContent::Symlink {
                target: "t".into(),
            }));
        assert!(!fits_held_session(
            &["l"],
            &ByPath::from_pairs([("l", link)]).unwrap(),
            &ByPath::default()
        ));
    }
}
