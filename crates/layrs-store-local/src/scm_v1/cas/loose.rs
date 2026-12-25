//! Objects too large for a pack, each in a file of its own.
use super::*;
use crate::rename::atomic_replace;

/// Canonical bytes that decoded and hashed as `object_id`, with their BLAKE3.
/// A copy read back with the same bytes is that object: it is compared, not
/// decoded again.
#[derive(Debug)]
struct Validated {
    object_id: StoreObjectId,
    bytes: Vec<u8>,
    hash: blake3::Hash,
}

impl Validated {
    fn new(object_id: StoreObjectId, bytes: Vec<u8>) -> CasResult<Self> {
        validate_stored_bytes(&object_id, &bytes)?;
        Ok(Self {
            hash: blake3::hash(&bytes),
            object_id,
            bytes,
        })
    }

    /// Whether the file at `path`, published under this object's name, holds
    /// its bytes. One that cannot be read does not.
    fn is_held_by(&self, file: &mut PinnedFile, path: &Path) -> CasResult<bool> {
        let bytes = read_pinned(file.file_mut(), path);
        // Before a sound file is taken for a damaged one.
        if blake3::hash(&self.bytes) != self.hash {
            return Err(corruption(
                &self.object_id,
                "object changed in memory after its validation",
            ));
        }
        Ok(bytes.is_ok_and(|bytes| bytes == self.bytes))
    }

    fn mismatch(&self) -> CasError {
        CasError::ExistingObjectMismatch {
            kind: self.object_id.kind(),
            id: self.object_id.to_string(),
        }
    }
}

/// An object written to its staging file.
#[derive(Debug)]
struct StagedObject {
    object: Validated,
    name: String,
    path: PathBuf,
}

impl NativeCas {
    /// Makes sure the loose file of `object_id` holds `bytes`: published now,
    /// or found there and verified. Only a damaged file is ever replaced. It
    /// is durable once the running batch ends.
    pub(super) fn install_loose(&self, object_id: StoreObjectId, bytes: Vec<u8>) -> CasResult<()> {
        let object = Validated::new(object_id, bytes)?;
        if self.take_published(&object)? {
            return Ok(());
        }
        let staged = self.stage(object)?;
        self.publish(&staged)
    }

    /// Whether `object` was published already: its file is then verified and
    /// taken, without staging; a damaged one is not. Its directory is synced
    /// with the batch, as the process that published it may have died before it
    /// did.
    fn take_published(&self, object: &Validated) -> CasResult<bool> {
        let (shard, name) = object_shard(&object.object_id)?;
        let mut path = self.objects_dir.clone();
        let mut directory = self.pinned_objects()?;
        for component in shard {
            path.push(component);
            directory = match directory.open_child(OsStr::new(component)) {
                Ok(child) => child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(io_error("inspect object shard", &path, error)),
            };
        }
        let target = path.join(name);
        let mut existing = match directory.open_file(OsStr::new(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(io_error("inspect publication target", &target, error)),
        };
        if !object.is_held_by(&mut existing, &target)? {
            return Ok(false);
        }
        self.sync_or_defer(&path, &directory)?;
        crate::perf::count("cas.put_existing", 1);
        Ok(true)
    }

    /// Writes, syncs and rereads one exclusive staging file.
    fn stage(&self, object: Validated) -> CasResult<StagedObject> {
        let _span = crate::perf::span("cas.stage");
        let (mut file, name) = self.new_staging_file()?;
        let path = self.staging_dir.join(&name);
        file.file_mut()
            .write_all(&object.bytes)
            .map_err(|error| io_error("write staged object", &path, error))?;
        self.hit(CasFaultPoint::BeforeStagingSync)?;
        {
            let _span = crate::perf::span("cas.file_sync");
            self.sync_file(&file, &path)?;
        }
        self.hit(CasFaultPoint::AfterStagingSync)?;
        if read_pinned(file.file_mut(), &path)? != object.bytes {
            return Err(corruption(
                &object.object_id,
                "staging reread differs from encoded bytes",
            ));
        }
        self.hit(CasFaultPoint::AfterStagingValidation)?;
        Ok(StagedObject { object, name, path })
    }

    /// Publishes a staged object. A file already there is kept if it holds the
    /// object (another worker published it meanwhile), else it is damaged: the
    /// staged copy, synced and reread, takes its place.
    fn publish(&self, staged: &StagedObject) -> CasResult<()> {
        let _span = crate::perf::span("cas.install");
        let object = &staged.object;
        let mut source = self
            .pinned_staging()?
            .open_file(OsStr::new(&staged.name))
            .map_err(|error| io_error("open staged object", &staged.path, error))?;
        if read_pinned(source.file_mut(), &staged.path)? != object.bytes {
            return Err(corruption(
                &object.object_id,
                "staging object changed before publication",
            ));
        }
        let (shard, name) = object_shard(&object.object_id)?;
        let (directory, path) = self.ensure_shard(shard)?;
        let (name, target) = (OsStr::new(name), path.join(name));
        self.hit(CasFaultPoint::BeforePublication)?;
        let reread = || {
            directory
                .open_file(name)
                .map_err(|error| io_error("reread published object", &target, error))
        };
        let taken = publish_no_clobber(&source, &directory, name)?;
        let mut published = reread()?;
        let held = object.is_held_by(&mut published, &target)?;
        if taken && !held {
            // At once: a crash leaves one of the two, and a sound file that
            // could not be read loses nothing. Windows moves only closed files.
            drop((published, source));
            directory
                .verify_path_identity()
                .and_then(|()| atomic_replace(&staged.path, &target))
                .map_err(|error| io_error("replace damaged object", &target, error))?;
            if !object.is_held_by(&mut reread()?, &target)? {
                return Err(object.mismatch());
            }
            return self.sync_or_defer(&path, &directory);
        }
        if !held || (!taken && !source.same_file(&published)) {
            return Err(object.mismatch());
        }
        self.hit(CasFaultPoint::AfterPublication)?;
        self.sync_or_defer(&path, &directory)?;
        self.hit(CasFaultPoint::AfterObjectDirectorySync)?;
        self.cleanup_staging(&source, &staged.path, PUBLICATION_MOVES && !taken)
    }

    /// The directory of `shard` under `objects`, created if needed, with its
    /// path. Its own entries are the caller's to sync.
    fn ensure_shard(&self, shard: [&str; 3]) -> CasResult<(PinnedDirectory, PathBuf)> {
        let mut path = self.objects_dir.clone();
        let mut directory = self.pinned_objects()?;
        for component in shard {
            let child = directory
                .ensure_child_unsynced(OsStr::new(component))
                .map_err(|error| io_error("create object shard", &path, error))?;
            self.sync_or_defer(&path, &directory)?;
            path.push(component);
            directory = child;
        }
        Ok((directory, path))
    }

    pub(super) fn read_loose(&self, object_id: &StoreObjectId) -> CasResult<CanonicalObject> {
        let (mut file, path) = self.open_loose(object_id)?;
        validate_stored_bytes(object_id, &read_pinned(&mut file, &path)?)
    }

    pub(super) fn stream_loose_chunk(
        &self,
        object_id: &StoreObjectId,
        consume: &mut impl FnMut(&[u8]),
    ) -> CasResult<u64> {
        let (mut file, path) = self.open_loose(object_id)?;
        stream_and_verify_chunk(&mut file, object_id, &path, consume)
    }

    /// The loose file at `object_id`'s derived path, opened through the
    /// pinned objects directory.
    fn open_loose(&self, object_id: &StoreObjectId) -> CasResult<(fs::File, PathBuf)> {
        let relative = object_relative_path(object_id)?;
        let path = self.objects_dir.join(&relative);
        match self
            .pinned_objects_for_read()?
            .open_relative_for_read(&relative)
        {
            Ok(file) => Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(CasError::NotFound {
                kind: object_id.kind(),
                id: object_id.to_string(),
            }),
            Err(error) => Err(io_error("open CAS object", &path, error)),
        }
    }
}

fn read_pinned(file: &mut fs::File, path: &Path) -> CasResult<Vec<u8>> {
    const MAX_CANONICAL_BYTES: u64 = 64 * 1024 * 1024;
    let failed = |error| io_error("read object", path, error);
    let too_large = || {
        failed(io::Error::new(
            io::ErrorKind::InvalidData,
            "canonical object exceeds 64 MiB",
        ))
    };
    let length = file.metadata().map_err(failed)?.len();
    if length > MAX_CANONICAL_BYTES {
        return Err(too_large());
    }
    file.seek(SeekFrom::Start(0)).map_err(failed)?;
    let mut bytes = Vec::with_capacity(length as usize);
    file.take(MAX_CANONICAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.len() as u64 > MAX_CANONICAL_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}
