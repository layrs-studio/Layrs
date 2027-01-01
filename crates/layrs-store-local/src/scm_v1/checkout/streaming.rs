use super::super::change_index::StatKey;
use super::*;
use layrs_core::scm::{Chunk, FileManifest};
mod hash;
mod scan;
mod subtrees;

/// Vouches for a regular file from its listing metadata alone (a change
/// index, ADR 0025). Shared by the threads that walk subtrees in parallel.
pub type Trust<'t> = dyn Fn(&str, &fs::Metadata) -> Option<TrustedFile> + Sync + 't;

/// What a capture reads, for its observer.
pub enum ReadContent {
    /// Of a file of several, whose manifest comes after them if the file does
    /// not change meanwhile.
    Chunk(Chunk),
    /// A file, with its chunk if it has only one.
    File(Box<FileManifest>, Option<Chunk>),
}

/// Takes what a capture reads, in memory that only the observer bounds. It may
/// be given the same content twice, and content of an attempt that was unstable:
/// it may store it, but no Step names it.
pub type Observe<'o> = dyn FnMut(ReadContent) -> io::Result<()> + 'o;

/// How many times a capture reads the folder.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Passes {
    /// Until two passes are equal, or the first one to what is expected, each
    /// listing every folder again once it is read: the only capture on the
    /// strength of which files may be deleted or replaced.
    Equal,
    /// The first complete one, for what only records content, as git add does,
    /// or only tells, as git status does. Each hashed file is still one stable
    /// read, but folders are not listed again: an entry created or removed
    /// meanwhile may be found or not, and the next capture sees it. A later
    /// materialization checks every path it touches against what it expects
    /// there, and refuses untracked entries in its way.
    Single,
}

impl CheckoutReader {
    /// Reads the folder, bounded at a time per worker to a file, or to a chunk
    /// of a large one (at most `MAX_FIXED_CHUNK_BYTES`). `tracked` paths are
    /// kept even if ignored. `expected` is what the folder should hold, its base
    /// Step for example. A regular file that `trust` vouches for is not opened;
    /// every other file, listing and identity is checked.
    pub fn capture_streaming(
        &self,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: Option<&Trust<'_>>,
        passes: Passes,
        observe: &mut Observe<'_>,
    ) -> io::Result<TrustedCapture> {
        let _span = crate::perf::span("checkout.capture");
        // The caller's projection only: a pass is compared with the previous
        // one, whose new content the Store may not hold.
        let stored = expected
            .filter(|_| self.expected_stored)
            .and_then(SortedPaths::new);
        let relist = passes == Passes::Equal;
        let mut previous: Option<Vec<CheckoutProjectionEntry>> = None;
        let mut change = unstable();
        for attempt in 0..3 {
            let first = attempt == 0;
            let current = self.scan_once(
                scan::Request {
                    max_entries: self.max_entries,
                    tracked,
                    trust,
                    stored,
                    listings: self.listings.as_ref().filter(|_| first && !relist),
                    relist,
                },
                observe,
                // A pass equal to the previous one was validated with it.
                previous.as_deref().or(expected),
            );
            match current {
                Ok(current) => {
                    let before = previous.as_deref().or(expected.filter(|_| first));
                    if passes == Passes::Single || before == Some(current.entries.as_slice()) {
                        return Ok(current);
                    }
                    if let Some(before) = before {
                        let pairs = before.iter().zip(&current.entries);
                        let same = pairs.take_while(|(before, now)| before == now).count();
                        let differing = before
                            .get(same)
                            .into_iter()
                            .chain(current.entries.get(same));
                        if let Some(path) = differing.map(|entry| &entry.path).min() {
                            change = named(unstable(), path);
                        }
                    }
                    previous = Some(current.entries);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    previous = None;
                    change = e;
                }
                Err(e) => return Err(e),
            }
        }
        Err(change)
    }

    /// `capture_streaming` for what only looks: nothing of the files is kept.
    pub fn observe(
        &self,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: Option<&Trust<'_>>,
        passes: Passes,
    ) -> io::Result<TrustedCapture> {
        self.capture_streaming(tracked, expected, trust, passes, &mut |_| Ok(()))
    }

    /// One pass over the whole folder, whose result is representable.
    fn scan_once(
        &self,
        request: scan::Request<'_>,
        observe: &mut Observe<'_>,
        expected: Option<&[CheckoutProjectionEntry]>,
    ) -> io::Result<TrustedCapture> {
        let _span = crate::perf::span("checkout.scan_pass");
        self.directory.verify_path_identity()?;
        let ignored = super::super::checkout_ignore::IgnoreRules::load(&self.directory)?;
        let totals = scan::Totals::default();
        let context = scan::Context {
            request,
            ignored: &ignored,
            totals: &totals,
        };
        let found = scan::scan(context, observe, self.directory.try_clone()?)?;
        let _validate_span = crate::perf::span("scan.validate");
        // A pass equal to the expected projection (read from an admitted Step,
        // where it was validated) is representable; any other is validated: its
        // paths, lengths and symlink targets here, only what it adds to the
        // expected one when there is one. No Tree is built: a capture that
        // records (`init`, a step) builds and checks every Tree itself (its
        // snapshot) before recording anything, so building them here too cost a
        // second whole-checkout pass.
        match expected {
            Some(expected) if expected == found.entries.as_slice() => {}
            Some(expected) => {
                super::projection::validate_observed_projection_beside(&found.entries, expected)?
            }
            None => super::projection::validate_observed_projection(&found.entries)?,
        }
        self.directory.verify_path_identity()?;
        Ok(found)
    }
}

/// What a capture found.
#[derive(Default)]
pub struct TrustedCapture {
    pub entries: Vec<CheckoutProjectionEntry>,
    /// The stamp of every file hashed by the returned pass, as it was read: none
    /// where the platform dates no file.
    pub hashed: Vec<(String, Option<StatKey>)>,
    /// Regular files vouched for by the trust hook (not opened).
    pub trusted: usize,
    /// What the checkout leaves out, unsorted: ignored entries, each folder
    /// named without being walked where no rule brings back what it holds,
    /// and the metadata of Layrs and git.
    pub left_out: Vec<String>,
}

impl TrustedCapture {
    fn extend(&mut self, other: Self) {
        self.entries.extend(other.entries);
        self.hashed.extend(other.hashed);
        self.trusted += other.trusted;
        self.left_out.extend(other.left_out);
    }
}

/// A regular file the caller vouches for (`Trust`).
pub struct TrustedFile {
    pub file_id: layrs_core::scm::FileId,
    pub length: u64,
    pub executable: bool,
}
