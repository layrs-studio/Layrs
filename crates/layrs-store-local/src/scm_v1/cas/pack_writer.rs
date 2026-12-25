//! A pack being written: in memory while it may be registered inline, else a
//! staging file, sealed and published once.
use super::pack::{self, PackBuilder};
use super::*;
use crate::scm_v1::forced::forced;
use std::ffi::OsString;
use std::sync::OnceLock;

/// A pack's registration: name, metadata digest, logical entries.
pub(super) type PackRegistration = (OsString, [u8; 32], u64);

/// Where a pack being written goes: memory while it may still be registered
/// inline, else its staging file.
pub(super) enum PackSink {
    Memory(Vec<u8>),
    File {
        file: PinnedFile,
        /// A staging pack's shared staging lease; none for a maintenance
        /// pack built in the packs directory.
        _lease: Option<StagingLease>,
    },
}

impl io::Write for PackSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Memory(image) => {
                image.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            Self::File { file, .. } => file.file_mut().write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Memory(_) => Ok(()),
            Self::File { file, .. } => file.file_mut().flush(),
        }
    }
}

/// The pack being written by one `put_ordered` batch or consolidation.
pub(super) struct OpenPack {
    pub(super) sink: PackSink,
    pub(super) path: PathBuf,
    pub(super) builder: PackBuilder,
    pub(super) published: bool,
    /// The largest image registered inline (0: a file from the start).
    pub(super) inline_limit: usize,
}

impl OpenPack {
    pub(super) fn file(&self) -> CasResult<&PinnedFile> {
        match &self.sink {
            PackSink::File { file, .. } => Ok(file),
            PackSink::Memory(_) => Err(io_error(
                "write CAS pack",
                &self.path,
                io::Error::other("pack is in memory"),
            )),
        }
    }
}

impl Drop for OpenPack {
    fn drop(&mut self) {
        // An unpublished staging pack is never referenced. After a Windows
        // rename the handle names the published pack: never unlink it.
        #[cfg(windows)]
        if self.published {
            return;
        }
        if let PackSink::File { file, .. } = &self.sink {
            let _ = file.unlink();
        }
    }
}

/// The largest image `cas_pack_inline` accepts (its CHECK).
pub(super) const MAX_INLINE_IMAGE_BYTES: usize = 1024 * 1024;

/// Bytes up to which a batch's pack is kept in memory and registered inline, by
/// default: `LAYRS_CAS_INLINE_MAX` (bytes; 0 never inlines; at most
/// `MAX_INLINE_IMAGE_BYTES`), else 256 KiB.
fn default_inline_pack_limit() -> usize {
    static FROM_ENV: OnceLock<usize> = OnceLock::new();
    *FROM_ENV.get_or_init(|| {
        std::env::var("LAYRS_CAS_INLINE_MAX")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(256 * 1024)
            .min(MAX_INLINE_IMAGE_BYTES)
    })
}

impl NativeCas {
    pub(super) fn inline_pack_limit(&self) -> usize {
        forced(&self.root)
            .inline_pack_limit
            .map_or_else(default_inline_pack_limit, |limit| {
                limit.min(MAX_INLINE_IMAGE_BYTES)
            })
    }

    /// A new pack: in memory while it may be registered inline (up to
    /// `inline_limit` bytes), else a staging file under a shared staging
    /// lease.
    pub(super) fn open_new_pack(&self, inline_limit: usize) -> CasResult<OpenPack> {
        if inline_limit > 0 {
            let mut sink = PackSink::Memory(Vec::new());
            let path = self.staging_dir.join("inline-pack");
            let builder = PackBuilder::start(&mut sink)
                .map_err(|error| io_error("write CAS pack", &path, error))?;
            return Ok(OpenPack {
                sink,
                path,
                builder,
                published: false,
                inline_limit,
            });
        }
        let lease = StagingLease::shared(&self.staging_lease_path)?;
        let staging = self.pinned_staging()?;
        let (file, path) = create_staging_pack(&staging, &self.staging_dir)?;
        let mut sink = PackSink::File {
            file,
            _lease: Some(lease),
        };
        let builder = PackBuilder::start(&mut sink)
            .map_err(|error| io_error("write CAS pack", &path, error))?;
        Ok(OpenPack {
            sink,
            path,
            builder,
            published: false,
            inline_limit: 0,
        })
    }

    /// Moves a pack kept in memory to a staging file once it outgrows the
    /// inline limit.
    pub(super) fn spill_if_over(&self, open: &mut OpenPack) -> CasResult<()> {
        match &open.sink {
            PackSink::Memory(image) if image.len() > open.inline_limit => self.spill(open),
            _ => Ok(()),
        }
    }

    /// Moves a pack kept in memory to a staging file.
    fn spill(&self, open: &mut OpenPack) -> CasResult<()> {
        let PackSink::Memory(image) = &open.sink else {
            return Ok(());
        };
        let _span = crate::perf::span("cas.pack_spill");
        let lease = StagingLease::shared(&self.staging_lease_path)?;
        let staging = self.pinned_staging()?;
        let (mut file, path) = create_staging_pack(&staging, &self.staging_dir)?;
        let written = file.file_mut().write_all(image);
        let spilled = PackSink::File {
            file,
            _lease: Some(lease),
        };
        // From here the staging file is the pack (removed if it fails).
        let PackSink::Memory(_) = std::mem::replace(&mut open.sink, spilled) else {
            unreachable!("checked above");
        };
        open.path = path;
        written.map_err(|error| io_error("write CAS pack", &open.path, error))
    }

    /// Seals and publishes `open`: inline when it fits (its image validated
    /// as untrusted input, as a reread file is), else as a pack file. Returns
    /// its registration and, inline, its image.
    #[allow(clippy::type_complexity)]
    pub(super) fn publish_pack(
        &self,
        mut open: OpenPack,
    ) -> CasResult<(
        PackRegistration,
        Option<Vec<u8>>,
        PackStats,
        super::keys::PackKeys,
    )> {
        let builder = std::mem::replace(&mut open.builder, empty_builder());
        let sealed = builder
            .finish(&mut open.sink)
            .map_err(|error| io_error("write CAS pack index", &open.path, error))?;
        if let PackSink::Memory(image) = &open.sink {
            if image.len() <= open.inline_limit {
                let _span = crate::perf::span("cas.pack_inline");
                let image = std::mem::take(match &mut open.sink {
                    PackSink::Memory(image) => image,
                    PackSink::File { .. } => unreachable!("checked above"),
                });
                let name = pack::new_pack_name();
                let path = self.inline_label(&name);
                let index =
                    pack::verify_written_from(pack::PackSource::Image(&image), &path, &sealed)?;
                self.hit(CasFaultPoint::BeforePackPublication)?;
                self.hit(CasFaultPoint::AfterPackPublication)?;
                crate::perf::count("cas.pack_objects", sealed.logical);
                return Ok((
                    (name, sealed.digest, sealed.logical),
                    Some(image),
                    pack_stats(&index),
                    sealed.keys,
                ));
            }
        }
        // Not inline (decided once): the pack is a file.
        self.spill(&mut open)?;
        let (registration, stats) = self.publish_pack_file(open, &sealed)?;
        Ok((registration, None, stats, sealed.keys))
    }

    fn publish_pack_file(
        &self,
        mut open: OpenPack,
        sealed: &pack::SealedPack,
    ) -> CasResult<(PackRegistration, PackStats)> {
        let _span = crate::perf::span("cas.pack_publish");
        let path = open.path.clone();
        {
            let _span = crate::perf::span("cas.pack_sync");
            let file = open.file()?;
            match self.batch_mode()? {
                Some(BatchDurability::JournalOrdered) => write_through(file.file()),
                _ => file.file().sync_all(),
            }
            .map_err(|error| io_error("sync CAS pack", &path, error))?;
        }
        let stats = {
            let _span = crate::perf::span("cas.pack_verify");
            pack_stats(&pack::verify_written(open.file()?.file(), &path, sealed)?)
        };
        self.hit(CasFaultPoint::BeforePackPublication)?;
        let objects = self.pinned_objects()?;
        let packs_path = self.objects_dir.join(PACKS_DIR);
        let packs = objects
            .ensure_child_unsynced(OsStr::new(PACKS_DIR))
            .map_err(|error| io_error("create CAS packs directory", &packs_path, error))?;
        let objects_dir = self.objects_dir.clone();
        let deferred = self.defer_directory(&objects_dir, &objects)?
            && self.defer_directory(&packs_path, &packs)?;
        let name = pack::new_pack_name();
        let target = packs_path.join(&name);
        if publish_no_clobber(open.file()?, &packs, &name)? {
            return Err(io_error(
                "publish CAS pack",
                &target,
                io::Error::new(io::ErrorKind::AlreadyExists, "pack name collision"),
            ));
        }
        // From here the file is the published pack (a Windows rename moved
        // the handle): never unlink it.
        open.published = true;
        let installed = packs
            .open_file(&name)
            .map_err(|error| io_error("reread published CAS pack", &target, error))?;
        if !open.file()?.same_file(&installed) {
            return Err(pack::pack_corruption(
                &target,
                "published pack is not the file written",
            ));
        }
        self.hit(CasFaultPoint::AfterPackPublication)?;
        if !deferred {
            for directory in [&packs, &objects] {
                sync_directory_compatible(directory.sync())
                    .map_err(|error| io_error("sync CAS packs directory", &packs_path, error))?;
            }
        }
        self.cleanup_published_staging(open.file()?, &path, false)?;
        crate::perf::count("cas.pack_objects", sealed.logical);
        Ok(((name, sealed.digest, sealed.logical), stats))
    }
}

pub(super) fn empty_builder() -> PackBuilder {
    // Only replaces a builder being finished; never written.
    PackBuilder::start(&mut io::sink()).unwrap_or_else(|_| unreachable!("sink never fails"))
}

/// A new staging file for a pack.
fn create_staging_pack(
    staging: &PinnedDirectory,
    staging_dir: &Path,
) -> CasResult<(PinnedFile, PathBuf)> {
    let mut last_error = None;
    for _ in 0..64 {
        let name = staging_name();
        match staging.create_file(OsStr::new(&name)) {
            Ok(file) => return Ok((file, staging_dir.join(&name))),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(io_error("create CAS pack", staging_dir, error)),
        }
    }
    Err(io_error(
        "allocate CAS pack",
        staging_dir,
        last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "collision")),
    ))
}
