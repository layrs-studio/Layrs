//! The directories the CAS writes in, and how what a batch published there
//! becomes durable.
use super::*;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How a `put_ordered` batch becomes durable before it returns, and so before
/// any metadata can reference it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchDurability {
    /// Every object's data is synced; every directory the batch created or
    /// published into is synced once, after all objects, in parallel.
    Coalesced,
    /// NTFS: object data is written through to the device without a cache
    /// flush, directory updates are ordered by the NTFS journal, and one
    /// final flush of a marker created after every publication persists the
    /// journal up to that point and the device cache (as git's batch mode).
    #[cfg_attr(not(windows), allow(dead_code))]
    JournalOrdered,
}

#[derive(Debug)]
pub(super) struct BatchState {
    mode: BatchDurability,
    /// Staging and objects directories pinned once for the batch; their path
    /// binding is rechecked before the batch is declared durable.
    staging: PinnedDirectory,
    objects: PinnedDirectory,
    /// The directories to sync at the end, by path.
    directories: BTreeMap<PathBuf, PinnedDirectory>,
    /// Whether the batch published a file: without one, nothing outside
    /// SQLite needs ordering before the commit (the batch's pack is inline).
    /// Registered copies a batch reuses were durable before their
    /// registration.
    files: bool,
}

/// The objects directory reads stay bound to, and when its path was checked.
#[derive(Debug)]
pub(super) struct ReadPin {
    objects: PinnedDirectory,
    verified_at: Instant,
}

/// How long reads trust the path of their pinned directory.
const PIN_RECHECK: Duration = Duration::from_millis(250);

impl NativeCas {
    pub(super) fn pinned_root(&self) -> CasResult<PinnedDirectory> {
        let directory = PinnedDirectory::open(&self.root)
            .map_err(|error| io_error("pin CAS root", &self.root, error))?;
        if directory.identity_token() != self.root_identity {
            return Err(io_error(
                "verify CAS root",
                &self.root,
                io::Error::other("Store filesystem identity changed"),
            ));
        }
        Ok(directory)
    }

    pub(super) fn pinned_objects(&self) -> CasResult<PinnedDirectory> {
        match self.batch_pin(|state| &state.objects)? {
            Some(objects) => Ok(objects),
            None => self.pin_objects(&self.pinned_root()?),
        }
    }

    pub(super) fn pinned_staging(&self) -> CasResult<PinnedDirectory> {
        match self.batch_pin(|state| &state.staging)? {
            Some(staging) => Ok(staging),
            None => self.pin_staging(&self.pinned_root()?),
        }
    }

    /// Objects directory for content-verified reads only (`read`, `verify`,
    /// chunk streaming): every byte read is checked against its content
    /// address, so the throttled path recheck cannot admit wrong content.
    /// Publication and staging use `pinned_objects`/`pinned_staging`.
    pub(super) fn pinned_objects_for_read(&self) -> CasResult<PinnedDirectory> {
        let reused = |error| io_error("reuse objects pin", &self.objects_dir, error);
        let mut pin = lock(&self.read_pin, &self.root)?;
        if let Some(pin) = pin
            .as_ref()
            .filter(|pin| pin.verified_at.elapsed() < PIN_RECHECK)
        {
            return pin.objects.try_clone().map_err(reused);
        }
        let objects = self.pin_objects(&self.pinned_root()?)?;
        let result = objects.try_clone().map_err(reused)?;
        *pin = Some(ReadPin {
            objects,
            verified_at: Instant::now(),
        });
        Ok(result)
    }

    fn pin_objects(&self, root: &PinnedDirectory) -> CasResult<PinnedDirectory> {
        root.open_child(OsStr::new(OBJECTS_DIR))
            .map_err(|error| io_error("pin objects directory", &self.objects_dir, error))
    }

    fn pin_staging(&self, root: &PinnedDirectory) -> CasResult<PinnedDirectory> {
        root.open_child(OsStr::new(STAGING_DIR))
            .map_err(|error| io_error("pin staging directory", &self.staging_dir, error))
    }

    /// A directory pinned for the current batch, if one runs.
    fn batch_pin(
        &self,
        select: impl Fn(&BatchState) -> &PinnedDirectory,
    ) -> CasResult<Option<PinnedDirectory>> {
        lock(&self.batch, &self.root)?
            .as_ref()
            .map(|state| {
                select(state)
                    .try_clone()
                    .map_err(|error| io_error("reuse batch pin", &self.root, error))
            })
            .transpose()
    }

    pub(super) fn in_batch(&self) -> CasResult<bool> {
        Ok(lock(&self.batch, &self.root)?.is_some())
    }

    /// Syncs the data of a file about to be published, or gives it to the
    /// device for the running batch to flush.
    pub(super) fn sync_file(&self, file: &PinnedFile, path: &Path) -> CasResult<()> {
        let mode = lock(&self.batch, &self.root)?
            .as_ref()
            .map(|state| state.mode);
        match mode {
            Some(BatchDurability::JournalOrdered) => write_through(file.file()),
            _ => file.file().sync_all(),
        }
        .map_err(|error| io_error("sync CAS file", path, error))
    }

    /// Makes the entries of `directory` durable: at the end of the running
    /// batch, or now.
    pub(super) fn sync_or_defer(&self, path: &Path, directory: &PinnedDirectory) -> CasResult<()> {
        let mut batch = lock(&self.batch, &self.root)?;
        let Some(state) = batch.as_mut() else {
            return sync_directory_compatible(directory.sync())
                .map_err(|error| io_error("sync CAS directory", path, error));
        };
        state.files = true;
        if state.mode == BatchDurability::Coalesced && !state.directories.contains_key(path) {
            let pinned = directory
                .try_clone()
                .map_err(|error| io_error("record batch directory", path, error))?;
            state.directories.insert(path.to_path_buf(), pinned);
        }
        Ok(())
    }

    pub(super) fn begin_batch(&self) -> CasResult<()> {
        let root = self.pinned_root()?;
        let state = BatchState {
            mode: batch_durability_for(&self.root),
            staging: self.pin_staging(&root)?,
            objects: self.pin_objects(&root)?,
            directories: BTreeMap::new(),
            files: false,
        };
        *lock(&self.batch, &self.root)? = Some(state);
        Ok(())
    }

    /// Ends the batch once everything it published is durable: the pinned
    /// paths are rechecked, then the deferred directories are synced
    /// (`Coalesced`) or the NTFS journal and device cache are flushed past
    /// every publication (`JournalOrdered`).
    pub(super) fn end_batch(&self) -> CasResult<()> {
        let Some(state) = lock(&self.batch, &self.root)?.take() else {
            return Ok(());
        };
        if !state.files {
            crate::perf::count("cas.batch_durability_skipped", 1);
            return Ok(());
        }
        let _span = crate::perf::span("cas.batch_durability");
        for (directory, path) in [
            (&state.staging, &self.staging_dir),
            (&state.objects, &self.objects_dir),
        ] {
            directory
                .verify_path_identity()
                .map_err(|error| io_error("verify batch pin", path, error))?;
        }
        match state.mode {
            BatchDurability::Coalesced => sync_directories(state.directories),
            BatchDurability::JournalOrdered => self.flush_journal(&state.staging),
        }
    }

    /// Ends a batch that failed, whose files nothing will reference.
    pub(super) fn abandon_batch(&self) {
        self.abandon_pack_batch();
        if let Ok(mut batch) = self.batch.lock() {
            *batch = None;
        }
    }

    /// Flushes a new marker file: the NTFS journal up to its creation, and the
    /// device cache.
    fn flush_journal(&self, staging: &PinnedDirectory) -> CasResult<()> {
        let (mut marker, name) = create_new_file(staging, &self.staging_dir, staging_name)?;
        let path = self.staging_dir.join(name);
        let flushed = marker
            .file_mut()
            .write_all(b"layrs batch durability marker\n")
            .and_then(|()| marker.file().sync_all());
        let removed = marker.unlink();
        flushed.map_err(|error| io_error("flush CAS batch", &path, error))?;
        match removed {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(io_error("remove durability marker", &path, error))
            }
            _ => Ok(()),
        }
    }
}

/// Locks a part of the state a view shares between its threads.
pub(super) fn lock<'a, T>(state: &'a Mutex<T>, root: &Path) -> CasResult<MutexGuard<'a, T>> {
    state
        .lock()
        .map_err(|_| io_error("lock CAS state", root, io::Error::other("poisoned")))
}

/// Syncs `directories` on a few threads.
fn sync_directories(directories: BTreeMap<PathBuf, PinnedDirectory>) -> CasResult<()> {
    const THREADS: usize = 8;
    let threads = THREADS.min(directories.len());
    let queue = Mutex::new(directories.into_iter());
    let next = || queue.lock().ok()?.next();
    let sync_all = || {
        while let Some((path, directory)) = next() {
            sync_directory_compatible(directory.sync())
                .map_err(|error| io_error("sync batch directory", &path, error))?;
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(sync_all)).collect();
        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    })
}

/// The batch durability a Store on this volume supports: journal ordering
/// on NTFS (directory updates are journaled metadata), coalesced syncs
/// anywhere else.
fn batch_durability_for(root: &Path) -> BatchDurability {
    #[cfg(windows)]
    {
        if super::super::change_index::local_ntfs(root) {
            return BatchDurability::JournalOrdered;
        }
    }
    let _ = root;
    BatchDurability::Coalesced
}

/// Writes a file's dirty data to the device without asking the device to
/// flush its cache (NtFlushBuffersFileEx FLUSH_FLAGS_NO_SYNC); the batch's
/// final flush persists it. Elsewhere, a full sync.
fn write_through(file: &std::fs::File) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Wdk::Storage::FileSystem::NtFlushBuffersFileEx;
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
        const FLUSH_FLAGS_NO_SYNC: u32 = 2;
        let mut status = IO_STATUS_BLOCK::default();
        let result = unsafe {
            NtFlushBuffersFileEx(
                file.as_raw_handle() as _,
                FLUSH_FLAGS_NO_SYNC,
                std::ptr::null(),
                0,
                &mut status,
            )
        };
        if result < 0 {
            // Unsupported here: fall back to the full per-file sync.
            return file.sync_all();
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        file.sync_all()
    }
}

pub(super) fn sync_directory_compatible(result: io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(1) => Ok(()),
        Err(error) => Err(error),
    }
}
