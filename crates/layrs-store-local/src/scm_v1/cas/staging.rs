//! Files written aside, then published under their name, never over another.
use super::*;

const STAGING_PREFIX: &str = "scm-v1-";

static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Whether a published file is its staging file moved, so that the staging
/// handle now names it; else the staging name is a second link to it.
pub(super) const PUBLICATION_MOVES: bool = cfg!(windows);

/// A name no other staging file has.
pub(crate) fn staging_name() -> String {
    let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{STAGING_PREFIX}{}-{nanos:032x}-{sequence:016x}.pending",
        std::process::id()
    )
}

/// Whether `staging_name` gave `name`.
pub(crate) fn is_staging_name(name: &str) -> bool {
    let hex = |part: &str, length| {
        part.len() == length && part.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    name.strip_prefix(STAGING_PREFIX)
        .and_then(|name| name.strip_suffix(".pending"))
        .map(|name| name.split('-').collect::<Vec<_>>())
        .is_some_and(|parts| match parts[..] {
            [process, nanos, sequence] => {
                process.parse::<u32>().is_ok() && hex(nanos, 32) && hex(sequence, 16)
            }
            _ => false,
        })
}

/// A new file in `directory`, which is at `path`, and the name `new_name`
/// gave it.
pub(super) fn create_new_file(
    directory: &PinnedDirectory,
    path: &Path,
    new_name: impl Fn() -> String,
) -> CasResult<(PinnedFile, String)> {
    const ATTEMPTS: usize = 64;
    let refused = |error| io_error("create CAS staging file", path, error);
    for _ in 0..ATTEMPTS {
        let name = new_name();
        match directory.create_file(OsStr::new(&name)) {
            Ok(file) => return Ok((file, name)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(refused(error)),
        }
    }
    Err(refused(io::ErrorKind::AlreadyExists.into()))
}

/// Publishes `source` as `name` in `destination`; `true` when that name was
/// taken, and is left as it is.
pub(super) fn publish_no_clobber(
    source: &PinnedFile,
    destination: &PinnedDirectory,
    name: &OsStr,
) -> CasResult<bool> {
    #[cfg(unix)]
    let taken = source.hard_link_to(destination, name);
    #[cfg(windows)]
    let taken = source.rename_to(destination, name);
    taken.map_err(|error| io_error("publish CAS file", Path::new(name), error))
}

impl NativeCas {
    pub(super) fn new_staging_file(&self) -> CasResult<(PinnedFile, String)> {
        create_new_file(&self.pinned_staging()?, &self.staging_dir, staging_name)
    }

    /// Removes the staging name of an object that is published. `moved`: this
    /// file is the published one (`PUBLICATION_MOVES`), and must stay.
    pub(super) fn cleanup_staging(
        &self,
        source: &PinnedFile,
        path: &Path,
        moved: bool,
    ) -> CasResult<()> {
        self.hit(CasFaultPoint::BeforeStagingCleanup)?;
        if !moved {
            source
                .verify_parent()
                .map_err(|error| io_error("verify staging parent", path, error))?;
            match source.unlink() {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(io_error("remove staging object", path, error));
                }
                _ => {}
            }
        }
        self.hit(CasFaultPoint::AfterStagingCleanup)?;
        if !self.in_batch()? {
            sync_directory_compatible(source.sync_parent())
                .map_err(|error| io_error("sync staging cleanup", path, error))?;
        }
        self.hit(CasFaultPoint::AfterStagingDirectorySync)
    }

    /// Removes what a killed process, or a write that failed, left in the
    /// staging directory: only a writer stages files, and one writer at a time
    /// holds the Store. Best effort: a leftover only costs its space.
    pub(super) fn remove_staging_leftovers(&self) {
        let Ok(entries) = fs::read_dir(&self.staging_dir) else {
            return;
        };
        let leftovers: Vec<_> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .filter(|name| name.to_string_lossy().starts_with(STAGING_PREFIX))
            .collect();
        if leftovers.is_empty() {
            return;
        }
        let Ok(staging) = self.pinned_staging() else {
            return;
        };
        for name in leftovers {
            let _ = staging.open_file(&name).and_then(|file| file.unlink());
        }
    }
}
