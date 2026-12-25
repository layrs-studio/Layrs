//! The Store a checkout write works on, bound to the very directories its
//! caller saw: a replaced Store or `metadata` folder is refused at every use.
use super::*;

pub(super) struct BoundStore<'a> {
    pub root: &'a Path,
    pub directory: PinnedDirectory,
    pub metadata: PinnedDirectory,
}

impl<'a> BoundStore<'a> {
    pub fn pin(root: &'a Path, identity: &str, metadata_identity: &str) -> io::Result<Self> {
        let pin = |path: &Path, expected: &str| {
            let directory = PinnedDirectory::open(path)?;
            if directory.identity_token() != expected {
                return Err(error("Store filesystem identity changed"));
            }
            Ok(directory)
        };
        Ok(Self {
            root,
            directory: pin(root, identity)?,
            metadata: pin(&root.join("metadata"), metadata_identity)?,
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
        store
            .with_filesystem_identity(&self.directory.identity_token())?
            .with_metadata_identity(&self.metadata.identity_token())
    }

    pub fn open_exclusive(&self) -> io::Result<NativeStoreExclusive> {
        open_exclusive(self.root)
            .map_err(error)?
            .with_filesystem_identity(&self.directory.identity_token())?
            .with_metadata_identity(&self.metadata.identity_token())
    }

    /// `repository`, which opens the Store by itself, bound to these
    /// directories.
    pub fn bind_repository(&self, repository: NativeScmRepository) -> NativeScmRepository {
        repository
            .with_store_identity(&self.directory.identity_token())
            .with_metadata_identity(&self.metadata.identity_token())
    }

    /// The folder of the attempt folders, created when missing.
    pub fn ensure_backups(&self) -> io::Result<PinnedDirectory> {
        self.metadata.ensure_child_unsynced(BACKUPS.as_ref())
    }
}
