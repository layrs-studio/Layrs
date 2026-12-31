//! The comparison of a folder with a view, on a few threads.
use super::encoding::{BaseFile, Entry};
use super::*;
use crate::layout::has_reparse_point;
use crate::scm_v1::checkout::{executable, list_with_metadata};
use crate::scm_v1::checkout_ignore::IgnoreRules;
use crate::scm_v1::checkout_paths::representable;
use layrs_core::scm::{FileId, FileIdHasher, MAX_CHECKOUT_ENTRIES, RepoPath, refuse_metadata};
use std::cmp::Ordering as Order;
use std::fs;
use std::io::Read;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

/// The most entries a view checks under the new folders of one folder;
/// past it, the full path decides.
const UNTRACKED_FOLDER_ENTRIES: usize = 256;

/// The largest unproven file a view hashes; a larger one takes the full
/// path.
const MAX_HASHED_BYTES: u64 = 64 * 1024 * 1024;

// What was found, by growing weight: the heaviest decides.
const CLEAN: u8 = 0;
/// The content of an entry is uncertain: a change found elsewhere still
/// decides.
const UNKNOWN: u8 = 1;
const CHANGED: u8 = 2;
/// The full path must decide, whatever else is found: an entry the scan may
/// refuse (a name it does not accept, an unexpected kind, a folder the view
/// does not walk) or a view it cannot trust. It dominates a change, so `status`
/// never answers where the full comparison fails.
const FALLBACK: u8 = 3;

/// What `view` says of the folder of `checkout`; for a capture, with the
/// `listings` it keeps.
pub(super) fn compare(
    view: &StatusView,
    checkout: &CheckoutReader,
    listings: Option<&Listings>,
) -> io::Result<Verdict> {
    let ignored = IgnoreRules::load(checkout.pinned())?;
    let walk = Walk {
        view,
        root: checkout.root(),
        ignored: &ignored,
        listings,
        work: Mutex::new(Queue {
            folders: vec![String::new()],
            pending: 1,
        }),
        ready: Condvar::new(),
        verdict: AtomicU8::new(CLEAN),
    };
    // A thread compares whole folders: never more threads than folders,
    // this one included.
    let threads = crate::parallelism().min(16).min(view.folders.len());
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(|| walk.work());
        }
        walk.work();
    });
    Ok(match walk.verdict.load(Ordering::Acquire) {
        CLEAN => Verdict::Clean,
        CHANGED => Verdict::Changed,
        // The full path decides.
        _ => Verdict::Unknown,
    })
}

/// One parallel comparison of a checkout with a view.
struct Walk<'a> {
    view: &'a StatusView,
    root: &'a Path,
    ignored: &'a IgnoreRules,
    /// For a capture (`proves_clean`): only `Clean` matters, no content is
    /// read, and once it is excluded the walk only goes on to keep listings.
    listings: Option<&'a Listings>,
    work: Mutex<Queue>,
    /// Signalled when folders are queued, or when the walk ends.
    ready: Condvar,
    verdict: AtomicU8,
}

struct Queue {
    folders: Vec<String>,
    /// Folders queued or being compared.
    pending: usize,
}

impl Walk<'_> {
    fn decide(&self, verdict: u8) {
        // Most entries weigh nothing: the shared value is only read for them.
        if verdict > self.verdict.load(Ordering::Acquire) {
            self.verdict.fetch_max(verdict, Ordering::AcqRel);
        }
    }

    /// Whether nothing found later can change the verdict: the walk stops.
    fn settled(&self) -> bool {
        match self.verdict.load(Ordering::Acquire) {
            CLEAN => false,
            FALLBACK => true,
            _ => self
                .listings
                .is_some_and(|listings| cfg!(windows) || listings.is_full()),
        }
    }

    /// Whether a change was found: content need not be read any more, but
    /// every entry is still listed, for what would make the scan refuse.
    fn changed(&self) -> bool {
        match self.verdict.load(Ordering::Relaxed) {
            CLEAN => false,
            UNKNOWN => self.listings.is_some(),
            _ => true,
        }
    }

    fn work(&self) {
        loop {
            // Waits (no spinning) for a folder, the end of the walk, or a
            // change found.
            let folder = {
                let mut work = self.work.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if self.settled() {
                        return;
                    }
                    if let Some(folder) = work.folders.pop() {
                        break folder;
                    }
                    if work.pending == 0 {
                        return;
                    }
                    work = self
                        .ready
                        .wait(work)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let children = self.compare(&folder).unwrap_or_else(|_| {
                // The full path reports the error itself.
                self.decide(FALLBACK);
                Vec::new()
            });
            let mut work = self.work.lock().unwrap_or_else(PoisonError::into_inner);
            work.pending = work.pending + children.len() - 1;
            let wake = !children.is_empty() || work.pending == 0 || self.settled();
            work.folders.extend(children);
            drop(work);
            if wake {
                self.ready.notify_all();
            }
        }
    }

    /// Compares one folder: its verdict is recorded; returns the tracked
    /// subfolders to compare next.
    fn compare(&self, folder: &str) -> io::Result<Vec<String>> {
        let disk = if folder.is_empty() {
            self.root.to_path_buf()
        } else {
            self.root.join(folder)
        };
        let identity = self.listings.and_then(|listings| listings.identify(&disk));
        let entries = list_with_metadata(&disk, MAX_CHECKOUT_ENTRIES)?;
        let Some(mut base) = self.view.folder(folder) else {
            self.decide(FALLBACK);
            return Ok(Vec::new());
        };
        let mut children = Vec::new();
        let mut listed = entries.iter().peekable();
        let mut next_base = base.next();
        loop {
            if self.settled() {
                return Ok(Vec::new());
            }
            let order = match (listed.peek(), &next_base) {
                (None, None) => break,
                (Some(_), None) => Order::Less,
                (None, Some(_)) => Order::Greater,
                (Some((name, _)), Some((base_name, _))) => {
                    name.as_bytes().cmp(base_name.as_bytes())
                }
            };
            match order {
                // On disk only.
                Order::Less => {
                    let (name, metadata) = listed.next().expect("peeked");
                    self.untracked(folder, name, metadata)?;
                }
                // In the base only: a tracked path is gone. The rest of the
                // folder is still listed.
                Order::Greater => {
                    self.decide(CHANGED);
                    next_base = base.next();
                }
                Order::Equal => {
                    let (name, metadata) = listed.next().expect("peeked");
                    let (_, entry) = next_base.take().expect("compared");
                    let path = Self::path(folder, name);
                    match self.tracked(&path, metadata, &entry)? {
                        CLEAN if matches!(entry, Entry::Folder) => children.push(path),
                        verdict => self.decide(verdict),
                    }
                    next_base = base.next();
                }
            }
        }
        if !base.finished() {
            // A malformed folder: decided by the full path.
            self.decide(FALLBACK);
        }
        if let Some((listings, identity)) = self.listings.zip(identity) {
            listings.keep(folder, (identity, entries));
        }
        Ok(children)
    }

    fn path(folder: &str, name: &str) -> String {
        if folder.is_empty() {
            name.to_owned()
        } else {
            format!("{folder}/{name}")
        }
    }

    /// An entry the base does not have: a new file is a change, a new folder is
    /// walked (bounded), anything else is left to the full path.
    fn untracked(&self, folder: &str, name: &str, metadata: &fs::Metadata) -> io::Result<()> {
        let path = Self::path(folder, name);
        match self.unknown_to_base(&path, name, metadata) {
            Untracked::Skipped => {}
            Untracked::Refused => self.decide(FALLBACK),
            Untracked::File => self.decide(CHANGED),
            // Not clean already: the scan reads it.
            Untracked::Folder | Untracked::Other if self.listings.is_some() && self.changed() => {}
            Untracked::Folder => {
                let mut budget = UNTRACKED_FOLDER_ENTRIES;
                self.untracked_folder(&path, &mut budget)?;
            }
            Untracked::Other => self.decide(FALLBACK),
        }
        Ok(())
    }

    /// A folder the base does not have: it changes nothing when it is empty or
    /// holds only ignored entries (captures keep no empty folder), as a folder
    /// emptied of tracked files that keeps an ignored cache. Its entries are
    /// checked as the scan checks them, up to `budget` of them; past it, the
    /// full path decides.
    fn untracked_folder(&self, path: &str, budget: &mut usize) -> io::Result<()> {
        for entry in fs::read_dir(self.root.join(path))? {
            if self.settled() {
                break;
            }
            let entry = entry?;
            let (Ok(name), Some(left)) = (entry.file_name().into_string(), budget.checked_sub(1))
            else {
                self.decide(FALLBACK);
                break;
            };
            *budget = left;
            let child = Self::path(path, &name);
            match self.unknown_to_base(&child, &name, &entry.metadata()?) {
                Untracked::Skipped => {}
                Untracked::File => self.decide(CHANGED),
                Untracked::Folder => self.untracked_folder(&child, budget)?,
                Untracked::Refused | Untracked::Other => self.decide(FALLBACK),
            }
        }
        Ok(())
    }

    /// What the scan makes of `path`, which the base does not have.
    fn unknown_to_base(&self, path: &str, name: &str, metadata: &fs::Metadata) -> Untracked {
        // Never part of a checkout, at any depth.
        if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
            return Untracked::Skipped;
        }
        // The scan refuses a name it does not accept before any ignore rule.
        if !RepoPath::parse(path).is_ok_and(|parsed| parsed.as_str() == path) {
            return Untracked::Refused;
        }
        if self.ignored.ignores(path, metadata.is_dir()) {
            return if metadata.is_dir() && self.ignored.has_exceptions {
                Untracked::Refused
            } else {
                Untracked::Skipped
            };
        }
        if has_reparse_point(metadata) {
            Untracked::Other
        } else if !representable(name, cfg!(windows))
            || (metadata.is_file() && refuse_metadata(path).is_err())
        {
            // The scan refuses this name.
            Untracked::Refused
        } else if metadata.is_file() {
            Untracked::File
        } else if metadata.is_dir() {
            Untracked::Folder
        } else {
            Untracked::Other
        }
    }

    /// What the listing of `path`, which the base holds as `entry`, says; a
    /// clean folder is still to compare.
    fn tracked(&self, path: &str, metadata: &fs::Metadata, entry: &Entry<'_>) -> io::Result<u8> {
        Ok(match entry {
            Entry::Folder if metadata.is_dir() && !has_reparse_point(metadata) => CLEAN,
            Entry::Folder => FALLBACK,
            Entry::Symlink(_) if !metadata.file_type().is_symlink() => FALLBACK,
            Entry::Symlink(_) if self.changed() => CLEAN,
            Entry::Symlink(target) => match fs::read_link(self.root.join(path))?.to_str() {
                Some(listed) if listed == *target => CLEAN,
                Some(_) => CHANGED,
                None => FALLBACK,
            },
            Entry::File(_) if !metadata.is_file() || has_reparse_point(metadata) => FALLBACK,
            Entry::File(base) if executable(metadata) != base.executable => CHANGED,
            Entry::File(base) => match StatKey::of(metadata) {
                Some(stat) => self.tracked_file(path, &stat, base)?,
                None => UNKNOWN,
            },
        })
    }

    /// A file listed with the key `stat`, by its proof or, without one still
    /// trusted, by its length and content.
    fn tracked_file(&self, path: &str, stat: &StatKey, base: &BaseFile) -> io::Result<u8> {
        let trusted = |proven: &StatKey, verified_at: i64| {
            proven == stat && stat.settled(self.view.margin_nanos, verified_at)
        };
        match &base.proof {
            Proof::Base(proven, verified_at) if trusted(proven, *verified_at) => return Ok(CLEAN),
            Proof::Other(proven, verified_at) if trusted(proven, *verified_at) => {
                return Ok(CHANGED);
            }
            _ => {}
        }
        if stat.length != base.length {
            return Ok(CHANGED);
        }
        if self.changed() {
            // Its content does not matter any more.
            return Ok(CLEAN);
        }
        // An unproven file is hashed, as git hashes its racily clean entries;
        // else the full path decides.
        let hashed = base
            .digest
            .filter(|_| self.listings.is_none() && base.length <= MAX_HASHED_BYTES);
        let Some(digest) = hashed else {
            return Ok(UNKNOWN);
        };
        let Some(content) = hash_regular(&self.root.join(path), base.length)? else {
            return Ok(UNKNOWN);
        };
        crate::perf::count("status_view.hashed", 1);
        let same = content.digest_bytes() == digest;
        Ok(if same { CLEAN } else { CHANGED })
    }
}

/// An entry the base does not have, as a scan sees it.
enum Untracked {
    /// Never captured, or ignored.
    Skipped,
    /// A name the scan refuses, or an ignored folder that may hold exceptions.
    Refused,
    File,
    Folder,
    /// A link or a special file.
    Other,
}

/// The content of the regular file at `path` when it is one of exactly `length`
/// bytes: opened without following a link, never blocking on a special file,
/// its kind and length checked on the opened handle. `None` otherwise.
fn hash_regular(path: &Path, length: u64) -> io::Result<Option<FileId>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: the link itself, never its target.
        options.custom_flags(0x0020_0000);
    }
    let Ok(file) = options.open(path) else {
        return Ok(None);
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || has_reparse_point(&metadata) || metadata.len() != length {
        return Ok(None);
    }
    hash_exactly(file, length)
}

/// The content of `file` when it has exactly `length` bytes: read a little at a
/// time, and never past one byte more.
pub(super) fn hash_exactly(file: impl Read, length: u64) -> io::Result<Option<FileId>> {
    let mut file = file.take(length.saturating_add(1));
    let mut hash = FileIdHasher::new();
    let mut buffer = vec![0; file.limit().min(64 * 1024) as usize];
    loop {
        match file.read(&mut buffer) {
            // All of `length` was read, and only the one byte more is left.
            Ok(0) => return Ok((file.limit() == 1).then(|| hash.finish())),
            Ok(read) => hash.update(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
