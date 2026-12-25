use super::{ByteRange, CasByteStream, CasLimits, PutOutcome, V3StoreError, V3StoreResult};
use crate::v3::cas::{
    file_stream, spool_encoded, validate_descriptor, verify_and_hold, verify_file,
};
use futures_util::{StreamExt, stream};
use layrs_sync::v3::{ObjectDescriptor, ObjectKind};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::UNIX_EPOCH,
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);
/// In a container every server has the same process id, before and after a
/// crash: this tells their temporary files apart.
static STARTED: LazyLock<u128> =
    LazyLock::new(|| UNIX_EPOCH.elapsed().map_or(0, |time| time.as_nanos()));
mod maintenance;
pub use maintenance::FsCasMaintenance;

#[derive(Clone)]
pub struct FsServerCas {
    root: PathBuf,
    limits: CasLimits,
    /// The object folders whose own names a crash cannot lose.
    folders: Arc<Mutex<BTreeSet<PathBuf>>>,
    // Every clone keeps the shared process-lifetime maintenance fence alive.
    _maintenance: Arc<std::fs::File>,
}

impl FsServerCas {
    pub async fn open(root: impl Into<PathBuf>, limits: CasLimits) -> V3StoreResult<Self> {
        let root = root.into();
        tokio::fs::create_dir_all(&root).await?;
        let maintenance = maintenance::shared(&root)?;
        match std::fs::symlink_metadata(root.join(".layrs-gc-active")) {
            Ok(_) => {
                return Err(V3StoreError::Backend(
                    "unfinished offline GC: resume maintenance before serving".into(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        tokio::fs::create_dir_all(root.join("objects")).await?;
        tokio::fs::create_dir_all(root.join("staging")).await?;
        sync_directory(root.join("objects")).await?;
        sync_directory(root.join("staging")).await?;
        sync_directory(root.clone()).await?;
        Ok(Self {
            root,
            limits,
            folders: Arc::default(),
            _maintenance: Arc::new(maintenance),
        })
    }

    pub fn limits(&self) -> CasLimits {
        self.limits
    }

    fn retain_fence(&self, stream: CasByteStream) -> CasByteStream {
        let guard = self._maintenance.clone();
        Box::pin(stream.map(move |item| {
            let _keep_alive = &guard;
            item
        }))
    }

    fn object_path(&self, descriptor: &ObjectDescriptor) -> PathBuf {
        self.root.join(storage_key(descriptor))
    }

    fn temp_path(&self) -> PathBuf {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        self.root.join("staging").join(format!(
            "{}.{}.{sequence}.upload",
            std::process::id(),
            *STARTED
        ))
    }

    /// Makes `folder`, two levels below `objects`, and its name durable.
    async fn create_folder(&self, folder: &Path) -> V3StoreResult<()> {
        let durable = || self.folders.lock().unwrap_or_else(PoisonError::into_inner);
        if durable().contains(folder) {
            return Ok(());
        }
        tokio::fs::create_dir_all(folder).await?;
        for parent in folder.ancestors().skip(1).take(2) {
            sync_directory(parent.to_path_buf()).await?;
        }
        durable().insert(folder.to_path_buf());
        Ok(())
    }
}

impl FsServerCas {
    pub async fn put_if_absent(
        &self,
        descriptor: &ObjectDescriptor,
        body: CasByteStream,
    ) -> V3StoreResult<PutOutcome> {
        validate_descriptor(descriptor, self.limits)?;
        let destination = self.object_path(descriptor);
        // A global CAS hit does not prove possession for a new Space. Consume
        // and verify the submitted bytes even when the immutable object exists.
        let temp = self.temp_path();
        let cleanup = TempCleanup(temp.clone());
        spool_encoded(
            body,
            &temp,
            descriptor.encoded_byte_len,
            self.limits.max_encoded_bytes,
        )
        .await?;
        verify_file(temp.clone(), descriptor.clone(), self.limits).await?;
        let parent = destination
            .parent()
            .ok_or_else(|| V3StoreError::Backend("object path has no parent".into()))?;
        self.create_folder(parent).await?;

        let outcome = match tokio::fs::hard_link(&temp, &destination).await {
            Ok(()) => PutOutcome::Installed,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                verify_file(destination.clone(), descriptor.clone(), self.limits).await?;
                PutOutcome::AlreadyPresent
            }
            Err(error) => return Err(error.into()),
        };
        // Also for an object already there: who linked it may not have come
        // this far yet.
        sync_directory(parent.to_path_buf()).await?;
        drop(cleanup);
        Ok(outcome)
    }

    /// Whether the object is there. One that is there is verified whole.
    pub async fn holds(&self, descriptor: &ObjectDescriptor) -> V3StoreResult<bool> {
        validate_descriptor(descriptor, self.limits)?;
        let path = self.object_path(descriptor);
        if !tokio::fs::try_exists(&path).await? {
            return Ok(false);
        }
        verify_file(path, descriptor.clone(), self.limits).await?;
        Ok(true)
    }

    pub async fn verified_stream(
        &self,
        descriptor: &ObjectDescriptor,
    ) -> V3StoreResult<CasByteStream> {
        self.verified_range(descriptor, ByteRange::full(descriptor.encoded_byte_len)?)
            .await
    }

    pub async fn verified_range(
        &self,
        descriptor: &ObjectDescriptor,
        range: ByteRange,
    ) -> V3StoreResult<CasByteStream> {
        if range.end_exclusive > descriptor.encoded_byte_len {
            return Err(V3StoreError::InvalidRange);
        }
        let path = self.object_path(descriptor);
        let held = verify_and_hold(path.clone(), descriptor.clone(), self.limits)
            .await
            .map_err(|error| match error {
                V3StoreError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    V3StoreError::NotFound
                }
                error => error,
            })?;
        let stream = match held {
            Some(bytes) => {
                let bytes = bytes.slice(range.start as usize..range.end_exclusive as usize);
                Box::pin(stream::iter((!bytes.is_empty()).then_some(Ok(bytes))))
            }
            None => file_stream(path, range).await?,
        };
        Ok(self.retain_fence(stream))
    }
}

struct TempCleanup(PathBuf);
impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn sync_directory(path: PathBuf) -> V3StoreResult<()> {
    tokio::task::spawn_blocking(move || {
        let directory = open_directory_for_sync(&path)?;
        directory.sync_all()
    })
    .await
    .map_err(|error| V3StoreError::Backend(error.to_string()))??;
    Ok(())
}

#[cfg(windows)]
fn open_directory_for_sync(path: &Path) -> std::io::Result<std::fs::File> {
    // `FlushFileBuffers` rejects directory handles on supported Rust/Windows
    // targets. A durable fence file in the same directory gives the volume a
    // flush point after the no-clobber link is installed.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path.join(".layrs-dir-fsync"))
}

#[cfg(not(windows))]
fn open_directory_for_sync(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Where the CAS keeps an object, below its root.
pub(crate) fn storage_key(descriptor: &ObjectDescriptor) -> String {
    let hex = &descriptor.object_id.as_str()[7..];
    let kind = kind_name(descriptor.kind);
    format!("objects/{kind}/{}/{hex}", &hex[..2])
}

fn kind_name(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Step => "step",
        ObjectKind::RepositoryView => "repository_view",
        ObjectKind::Chunk => "chunk",
        ObjectKind::FileManifest => "file_manifest",
        ObjectKind::Tree => "tree",
        ObjectKind::Conflict => "conflict",
        ObjectKind::Symlink => "symlink",
        ObjectKind::Tombstone => "tombstone",
        ObjectKind::Evidence => "evidence",
        ObjectKind::Product => "product",
        ObjectKind::PolicySet => "policy_set",
        ObjectKind::AuthorizationSnapshot => "authorization_snapshot",
    }
}
