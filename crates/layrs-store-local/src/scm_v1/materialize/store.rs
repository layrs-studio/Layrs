//! The Store a checkout write works on, bound to the very directories its
//! caller saw: a replaced Store or `metadata` folder is refused at every use.
use super::*;

pub(super) struct BoundStore<'a> {
    pub root: &'a Path,
    pub directory: PinnedDirectory,
    pub metadata: PinnedDirectory,
}

impl<'a> BoundStore<'a> {
    pub fn pin(target: &CheckoutTarget<'a>) -> io::Result<Self> {
        let pin = |path: &Path, expected: &str| {
            let directory = PinnedDirectory::open(path)?;
            if directory.identity_token() != expected {
                return Err(error("Store filesystem identity changed"));
            }
            Ok(directory)
        };
        let root = target.store_root;
        Ok(Self {
            root,
            directory: pin(root, target.store_identity)?,
            metadata: pin(&root.join("metadata"), target.metadata_identity)?,
        })
    }

    pub fn verify(&self) -> io::Result<()> {
        self.directory.verify_path_identity()?;
        self.metadata.verify_path_identity()
    }

    pub fn open(&self) -> io::Result<NativeStoreOpen> {
        self.bind(open(self.root).map_err(error)?)
    }

    /// `store`, opened by the caller, bound to these directories.
    pub fn bind(&self, store: NativeStoreOpen) -> io::Result<NativeStoreOpen> {
        store.with_identities(
            &self.directory.identity_token(),
            &self.metadata.identity_token(),
        )
    }

    pub fn open_exclusive(&self) -> io::Result<NativeStoreExclusive> {
        open_exclusive(self.root).map_err(error)?.with_identities(
            &self.directory.identity_token(),
            &self.metadata.identity_token(),
        )
    }

    /// A repository, which opens the Store by itself, bound to these
    /// directories.
    pub fn repository(&self) -> NativeScmRepository {
        NativeScmRepository::new(self.root)
            .with_short_acquisition()
            .with_identities(
                &self.directory.identity_token(),
                &self.metadata.identity_token(),
            )
    }
}

/// The file whose exclusive lock serializes a Worktree's checkout writes.
pub(super) fn checkout_lock_name(worktree: &WorktreeId) -> String {
    format!(
        "checkout-{}.lock",
        blake3::hash(worktree.as_str().as_bytes()).to_hex()
    )
}

/// Held until the returned file drops; refused as `WouldBlock` while another
/// write holds it.
pub(super) fn lock_checkout(
    metadata: &PinnedDirectory,
    worktree: &WorktreeId,
) -> io::Result<PinnedFile> {
    let name = checkout_lock_name(worktree);
    let file = match metadata.create_file(name.as_ref()) {
        Ok(file) => {
            file.file().sync_all()?;
            metadata.sync()?;
            file
        }
        Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {
            metadata.open_file(name.as_ref())?
        }
        Err(failure) => return Err(failure),
    };
    let held_elsewhere = fs2::lock_contended_error().raw_os_error();
    match fs2::FileExt::try_lock_exclusive(file.file()) {
        Err(failure) if failure.raw_os_error() == held_elsewhere => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another command is writing this folder: run this one again once it ends",
        )),
        locked => locked.map(|()| file),
    }
}

/// Waits for the end of the write that another process makes to the folder of
/// `target`; answers whether there was one. The caller holds no session of the
/// Store: that write needs it alone to end.
pub fn await_writer(target: &CheckoutTarget<'_>) -> io::Result<bool> {
    let store = BoundStore::pin(target)?;
    match lock_checkout(&store.metadata, target.worktree_id) {
        Err(failure) if failure.kind() == io::ErrorKind::WouldBlock => {
            let _span = crate::perf::span("materialize.await_writer");
            let name = checkout_lock_name(target.worktree_id);
            let file = store.metadata.open_file(name.as_ref())?;
            fs2::FileExt::lock_exclusive(file.file())?;
            Ok(true)
        }
        lock => lock.map(|_| false),
    }
}
