use super::*;
use layrs_core::scm::{Chunk, FileManifest};
mod hash;
mod scan;
mod subtrees;

/// Vouches for a regular file from its listing metadata alone (a change
/// index, ADR 0025). Shared by the threads that walk subtrees in parallel.
pub type Trust<'t> = dyn Fn(&str, &fs::Metadata) -> Option<TrustedFile> + Sync + 't;

impl CheckoutReader {
    /// Optimistic two-pass capture, bounded to one chunk at a time per worker
    /// (`fixed_chunk_bytes`: 1 MiB, up to 16 MiB for files above 1 GiB).
    /// The observer may receive duplicates or chunks from an unstable attempt;
    /// it must retain them only in a bounded private preparation, never publish.
    pub fn capture_streaming(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<(Vec<CheckoutProjectionEntry>, Vec<FileManifest>)> {
        self.capture_streaming_expecting(limits, tracked, None, observe, progress)
    }

    /// As `capture_streaming`, given the projection the checkout is expected
    /// to hold (e.g. its base Step). Two equal passes are what make a capture
    /// with no expectation meaningful; here every file read is itself checked
    /// stable (same inode, metadata and listing before/after), so a first pass
    /// exactly equal to `expected` proves the match and is accepted alone. Any
    /// other result needs two equal passes.
    pub fn capture_streaming_expecting(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<(Vec<CheckoutProjectionEntry>, Vec<FileManifest>)> {
        let captured = self.capture_passes(
            limits,
            tracked,
            expected,
            None,
            observe,
            progress,
            Passes::EQUAL,
        )?;
        Ok((captured.entries, captured.manifests))
    }

    /// As `capture_streaming_expecting`, where `trust` may vouch for a regular
    /// file from its listing metadata alone (a change index, ADR 0025): such a
    /// file is not opened. Every other file, listing and identity is checked.
    /// Returns the listing metadata of each file actually hashed,
    /// observed before it was read, so the caller can record what it proved.
    pub fn capture_streaming_trusting(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: &Trust<'_>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<TrustedCapture> {
        self.capture_passes(
            limits,
            tracked,
            expected,
            Some(trust),
            observe,
            progress,
            Passes::EQUAL,
        )
    }

    /// As `capture_streaming_trusting`, accepting the first complete pass: for
    /// a capture that only records content, as git add does. Every hashed file
    /// is still one stable observation, every pinned directory's identity is
    /// checked again, an unstable pass is retried, and every Tree is built and
    /// checked; but directories are not listed a second time: an entry created
    /// or removed in a directory while it is read may be recorded or not, and
    /// the next capture sees it. Every capture that records content uses it
    /// (`step`, `room step`, `init`, and the captures before a Layer switch, an
    /// Operation, publication or reception). Nothing is deleted or replaced on
    /// the strength of such a capture: a later materialization checks every
    /// path it touches against its expected content and refuses untracked
    /// entries in its way. Never use it for the verification preceding a
    /// deletion or replacement, which relists and asks for two equal passes.
    pub fn capture_streaming_trusting_single_pass(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: &Trust<'_>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<TrustedCapture> {
        self.capture_passes(
            limits,
            tracked,
            expected,
            Some(trust),
            observe,
            progress,
            Passes::SINGLE,
        )
    }

    /// A read-only observation of the folder for `status`, as git status
    /// makes it: one pass, each hashed file still one stable read, but the
    /// directories are not listed a second time to prove the pass atomic.
    /// Only per-file facts may be recorded from it (a file's own stable read
    /// against its own listing, as `status` refreshes racy index entries);
    /// never a result about the whole folder: never use it for a capture, or
    /// before deleting or replacing anything.
    pub fn observe_streaming_trusting(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: &Trust<'_>,
    ) -> io::Result<TrustedCapture> {
        self.capture_passes(
            limits,
            tracked,
            expected,
            Some(trust),
            &mut |_| Ok(()),
            &mut || Ok(()),
            Passes::SINGLE,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_passes(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: Option<&Trust<'_>>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
        passes: Passes,
    ) -> io::Result<TrustedCapture> {
        let _span = crate::perf::span("checkout.capture");
        // The caller's projection only: a pass is compared with the previous
        // one, whose new content no Store holds.
        let stored = expected
            .filter(|_| self.expected_stored)
            .and_then(SortedPaths::new);
        let mut previous: Option<TrustedCapture> = None;
        for attempt in 0..3 {
            progress()?;
            let first = attempt == 0;
            let current = self.scan_once(
                scan::Request {
                    limits,
                    tracked,
                    trust,
                    stored,
                    listings: self.listings.as_ref().filter(|_| first && !passes.relist),
                    relist: passes.relist,
                },
                observe,
                progress,
                // A pass equal to the previous one was validated with it.
                previous
                    .as_ref()
                    .map(|previous| previous.entries.as_slice())
                    .or(expected),
            );
            match current {
                Ok(current) => {
                    let same = previous.as_ref().is_some_and(|previous| {
                        previous.entries == current.entries
                            && previous.manifests == current.manifests
                    });
                    if passes.single
                        || same
                        || (first && expected == Some(current.entries.as_slice()))
                    {
                        return Ok(current);
                    }
                    previous = Some(current);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => previous = None,
                Err(e) => return Err(e),
            }
        }
        Err(unstable())
    }

    /// One pass over the whole folder, whose result is representable.
    fn scan_once(
        &self,
        request: scan::Request<'_>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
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
        let found = scan::scan(
            context,
            observe,
            progress,
            self.directory.try_clone()?,
            self.root.clone(),
        )
        .map_err(|error| match error.kind() {
            // Listed, then gone before it was read: the next pass sees it gone,
            // or finds the folder itself gone.
            io::ErrorKind::NotFound => unstable(),
            _ => error,
        })?;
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
            None => super::validate_observed_projection(&found.entries)?,
        }
        self.directory.verify_path_identity()?;
        Ok(found)
    }
}

/// How a capture reads the folder.
#[derive(Clone, Copy)]
struct Passes {
    /// The first complete pass is accepted.
    single: bool,
    /// Every completed directory is listed again and must be unchanged.
    relist: bool,
}

impl Passes {
    /// Two equal passes, or one equal to what is expected.
    const EQUAL: Self = Self {
        single: false,
        relist: true,
    };
    const SINGLE: Self = Self {
        single: true,
        relist: false,
    };
}

/// What a capture found.
#[derive(Default)]
pub struct TrustedCapture {
    pub entries: Vec<CheckoutProjectionEntry>,
    pub manifests: Vec<FileManifest>,
    /// Listing metadata of every file hashed by the returned pass.
    pub hashed: Vec<(String, fs::Metadata)>,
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
        self.manifests.extend(other.manifests);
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
