//! A pack being written, in memory while it may be registered inline, else in
//! a staging file; then sealed, verified and published once.
use super::keys::PackKeys;
use super::pack::{self, PackBuilder, PackIndex, PackSource, SealedPack};
use super::*;
use crate::scm_v1::forced::forced;

/// A new pack for SQLite to register.
#[derive(Debug)]
pub(crate) struct NewPack {
    pub(crate) name: String,
    /// The digest of its metadata.
    pub(crate) digest: [u8; 32],
    /// Its image when it is registered inline: it has no file.
    pub(crate) image: Option<Vec<u8>>,
    /// Its keys row.
    pub(crate) keys: PackKeys,
    /// What it will cost a consolidation.
    pub(crate) stats: PackStats,
}

impl NewPack {
    /// The pack that was `sealed`, whose reread `index` is, under a new name.
    pub(super) fn of(sealed: SealedPack, index: &PackIndex, image: Option<Vec<u8>>) -> Self {
        Self {
            name: pack::new_pack_name(),
            digest: sealed.digest,
            image,
            keys: sealed.keys,
            stats: PackStats::of(index),
        }
    }

    /// Registers this pack: returns its sequence.
    pub(crate) fn register(&self, connection: &rusqlite::Connection) -> rusqlite::Result<i64> {
        connection
            .prepare_cached("INSERT INTO cas_packs(name,index_digest) VALUES(?1,?2)")?
            .execute(rusqlite::params![self.name, self.digest])?;
        let seq = connection.last_insert_rowid();
        // Its image commits with it: durable with the transaction, no file.
        if let Some(image) = &self.image {
            connection
                .prepare_cached("INSERT INTO cas_pack_inline(pack_seq,image) VALUES(?1,?2)")?
                .execute(rusqlite::params![seq, image])?;
        }
        self.keys.insert(connection, seq, &self.digest)?;
        Ok(seq)
    }
}

/// The path errors give a pack in memory.
const IN_MEMORY: &str = "(in memory)";

/// The pack one batch or consolidation writes.
pub(super) struct OpenPack {
    pub(super) builder: PackBuilder,
    pub(super) output: PackOutput,
}

/// Where a pack being written goes.
pub(super) enum PackOutput {
    /// An image, registered inline unless it outgrows `limit`.
    Memory {
        image: Vec<u8>,
        limit: usize,
    },
    File(StagedPack),
}

/// A pack file under its temporary name, removed when this is dropped: an
/// unpublished pack is never referenced.
pub(super) struct StagedPack {
    file: PinnedFile,
    name: String,
    path: PathBuf,
    /// Its handle names the published pack (`PUBLICATION_MOVES`).
    moved: bool,
}

impl Drop for StagedPack {
    fn drop(&mut self) {
        if !self.moved {
            let _ = self.file.unlink();
        }
    }
}

impl PackOutput {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Memory { .. } => Path::new(IN_MEMORY),
            Self::File(staged) => &staged.path,
        }
    }
}

impl io::Write for PackOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Memory { image, .. } => image.write(bytes),
            Self::File(staged) => staged.file.file_mut().write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Memory { image, .. } => image.flush(),
            Self::File(staged) => staged.file.file_mut().flush(),
        }
    }
}

impl OpenPack {
    fn start(mut output: PackOutput) -> CasResult<Self> {
        let builder = PackBuilder::start(&mut output)
            .map_err(|error| io_error("write CAS pack", output.path(), error))?;
        Ok(Self { builder, output })
    }

    /// A pack file with a temporary name `new_name` makes, in `directory`,
    /// which is at `path`.
    pub(super) fn create_file(
        directory: &PinnedDirectory,
        path: &Path,
        new_name: impl Fn() -> String,
    ) -> CasResult<Self> {
        StagedPack::create(directory, path, new_name)
            .map(PackOutput::File)
            .and_then(Self::start)
    }

    pub(super) fn write<T>(
        &mut self,
        write: impl FnOnce(&mut PackBuilder, &mut PackOutput) -> io::Result<T>,
    ) -> CasResult<T> {
        write(&mut self.builder, &mut self.output)
            .map_err(|error| io_error("write CAS pack", self.output.path(), error))
    }

    pub(super) fn seal(mut self) -> CasResult<(PackOutput, SealedPack)> {
        let sealed = self
            .builder
            .finish(&mut self.output)
            .map_err(|error| io_error("write CAS pack index", self.output.path(), error))?;
        Ok((self.output, sealed))
    }
}

impl StagedPack {
    fn create(
        directory: &PinnedDirectory,
        path: &Path,
        new_name: impl Fn() -> String,
    ) -> CasResult<Self> {
        let (file, name) = create_new_file(directory, path, new_name)?;
        Ok(Self {
            file,
            path: path.join(&name),
            name,
            moved: false,
        })
    }

    pub(super) fn name(&self) -> &OsStr {
        OsStr::new(&self.name)
    }
}

/// The largest image `cas_pack_inline` accepts (its CHECK).
pub(super) const MAX_INLINE_IMAGE_BYTES: usize = 1024 * 1024;

/// Bytes up to which a batch's pack is kept in memory and registered inline.
const INLINE_IMAGE_BYTES: usize = 256 * 1024;

impl NativeCas {
    pub(super) fn inline_pack_limit(&self) -> usize {
        forced(&self.root)
            .inline_pack_limit
            .map_or(INLINE_IMAGE_BYTES, |limit| {
                limit.min(MAX_INLINE_IMAGE_BYTES)
            })
    }

    /// A new pack: in memory while it may be registered inline (up to
    /// `inline_limit` bytes), else a staging file.
    pub(super) fn open_new_pack(&self, inline_limit: usize) -> CasResult<OpenPack> {
        if inline_limit == 0 {
            return OpenPack::create_file(&self.pinned_staging()?, &self.staging_dir, staging_name);
        }
        OpenPack::start(PackOutput::Memory {
            image: Vec::new(),
            limit: inline_limit,
        })
    }

    /// Moves a pack kept in memory to a staging file once it outgrows the
    /// inline limit.
    pub(super) fn spill_if_over(&self, output: &mut PackOutput) -> CasResult<()> {
        match output {
            PackOutput::Memory { image, limit } if image.len() > *limit => {
                *output = PackOutput::File(self.spill(image)?);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The file of a pack that is not registered inline, whatever its size.
    pub(super) fn staged_file(&self, output: PackOutput) -> CasResult<StagedPack> {
        match output {
            PackOutput::Memory { image, .. } => self.spill(&image),
            PackOutput::File(staged) => Ok(staged),
        }
    }

    fn spill(&self, image: &[u8]) -> CasResult<StagedPack> {
        let _span = crate::perf::span("cas.pack_spill");
        let mut staged =
            StagedPack::create(&self.pinned_staging()?, &self.staging_dir, staging_name)?;
        staged
            .file
            .file_mut()
            .write_all(image)
            .map_err(|error| io_error("write CAS pack", &staged.path, error))?;
        Ok(staged)
    }

    /// Seals and publishes `open`: inline when it fits, else as a pack file.
    /// Either is reread and validated as untrusted input first.
    pub(super) fn publish_pack(&self, open: OpenPack) -> CasResult<NewPack> {
        let (mut output, sealed) = open.seal()?;
        self.spill_if_over(&mut output)?;
        match output {
            PackOutput::Memory { image, .. } => {
                let _span = crate::perf::span("cas.pack_inline");
                let written = PackSource::Image(&image);
                let index = pack::verify_written(written, Path::new(IN_MEMORY), &sealed)?;
                self.hit(CasFaultPoint::BeforePackPublication)?;
                self.hit(CasFaultPoint::AfterPackPublication)?;
                Ok(NewPack::of(sealed, &index, Some(image)))
            }
            PackOutput::File(staged) => {
                let _span = crate::perf::span("cas.pack_publish");
                let index = self.sync_and_verify(&staged, &sealed)?;
                let new = NewPack::of(sealed, &index, None);
                self.publish_pack_file(staged, &new.name)?;
                Ok(new)
            }
        }
    }

    /// Makes a sealed pack file durable, then rereads it.
    pub(super) fn sync_and_verify(
        &self,
        staged: &StagedPack,
        sealed: &SealedPack,
    ) -> CasResult<PackIndex> {
        {
            let _span = crate::perf::span("cas.pack_sync");
            self.sync_file(&staged.file, &staged.path)?;
        }
        let _span = crate::perf::span("cas.pack_verify");
        pack::verify_written(PackSource::File(staged.file.file()), &staged.path, sealed)
    }

    /// Publishes a synced and verified pack file as `name`. Its directory
    /// entry is durable now, or with the running batch: before SQLite names it.
    pub(super) fn publish_pack_file(&self, mut staged: StagedPack, name: &str) -> CasResult<()> {
        self.hit(CasFaultPoint::BeforePackPublication)?;
        let name = OsStr::new(name);
        let objects = self.pinned_objects()?;
        let (packs, packs_path) = self.ensure_packs_directory(&objects)?;
        let target = packs_path.join(name);
        if publish_no_clobber(&staged.file, &packs, name)? {
            return Err(io_error(
                "publish CAS pack",
                &target,
                io::Error::new(io::ErrorKind::AlreadyExists, "pack name collision"),
            ));
        }
        staged.moved = PUBLICATION_MOVES;
        let published = packs
            .open_file(name)
            .map_err(|error| io_error("reread published CAS pack", &target, error))?;
        if !staged.file.same_file(&published) {
            return Err(pack::pack_corruption(
                &target,
                "published pack is not the file written",
            ));
        }
        self.hit(CasFaultPoint::AfterPackPublication)?;
        self.sync_or_defer(&packs_path, &packs)?;
        // The packs directory may be new.
        self.sync_or_defer(&self.objects_dir, &objects)?;
        self.cleanup_staging(&staged.file, &staged.path, staged.moved)
    }

    /// The packs directory in `objects`, created if needed, with its path. Its
    /// entry in `objects` is the caller's to sync.
    pub(super) fn ensure_packs_directory(
        &self,
        objects: &PinnedDirectory,
    ) -> CasResult<(PinnedDirectory, PathBuf)> {
        let path = self.objects_dir.join(PACKS_DIR);
        let packs = objects
            .ensure_child_unsynced(OsStr::new(PACKS_DIR))
            .map_err(|error| io_error("open CAS packs directory", &path, error))?;
        Ok((packs, path))
    }
}
