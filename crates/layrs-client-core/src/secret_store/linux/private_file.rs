//! One file per token, in a folder of the user's configuration that only this
//! user can open.
use super::super::SecretStoreError;
use crate::user_folder::user_configuration_folder;
use fs2::FileExt;
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub(super) struct PrivateFiles {
    folder: PathBuf,
}

impl PrivateFiles {
    pub(super) fn of_user() -> Result<Self, SecretStoreError> {
        let configuration = user_configuration_folder().ok_or_else(|| {
            SecretStoreError::Unavailable(
                "this session has neither a keyring nor a configuration folder (HOME is not set)."
                    .to_string(),
            )
        })?;
        Ok(Self {
            folder: configuration.join("credentials"),
        })
    }

    pub(super) fn path(&self, target_name: &str) -> PathBuf {
        self.folder
            .join(blake3::hash(target_name.as_bytes()).to_hex().as_str())
    }

    pub(super) fn holds_token(&self, target_name: &str) -> bool {
        let file = self.path(target_name).symlink_metadata();
        file.is_ok_and(|file| file.len() > 0)
    }

    pub(super) fn read(&self, target_name: &str) -> Result<Option<String>, SecretStoreError> {
        let path = self.path(target_name);
        let read = || -> io::Result<String> {
            open_private(&self.folder, libc::O_DIRECTORY)?;
            let mut secret = String::new();
            open_private(&path, 0)?.read_to_string(&mut secret)?;
            Ok(secret)
        };
        match read() {
            Ok(secret) => Ok(Some(secret)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(failed("read", &path, error)),
        }
    }

    /// Replaces the file as a whole: a crash leaves the former token or the
    /// new one.
    pub(super) fn write(&self, target_name: &str, secret: &str) -> Result<(), SecretStoreError> {
        let path = self.path(target_name);
        let staged = path.with_extension("new");
        let write = || {
            let folder = self.create_folder()?;
            // One writer at a time, so that what a crash left is its own.
            folder.lock_exclusive()?;
            remove(&staged)?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staged)?;
            require_private(&file)?;
            file.write_all(secret.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&staged, &path)?;
            folder.sync_all()
        };
        write().map_err(|error| failed("write", &path, error))
    }

    pub(super) fn delete(&self, target_name: &str) -> Result<(), SecretStoreError> {
        let path = self.path(target_name);
        let delete = || {
            let folder = match open_private(&self.folder, libc::O_DIRECTORY) {
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
                folder => folder?,
            };
            folder.lock_exclusive()?;
            remove(&path)?;
            remove(&path.with_extension("new"))?;
            folder.sync_all()
        };
        delete().map_err(|error| failed("delete", &path, error))
    }

    fn create_folder(&self) -> io::Result<File> {
        if let Some(configuration) = self.folder.parent() {
            std::fs::create_dir_all(configuration)?;
        }
        match DirBuilder::new().mode(0o700).create(&self.folder) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error),
            _ => open_private(&self.folder, libc::O_DIRECTORY),
        }
    }
}

/// Opens what is at `path` itself, never what a link there points to.
fn open_private(path: &Path, flags: libc::c_int) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | flags)
        .open(path)?;
    require_private(&file)?;
    Ok(file)
}

fn require_private(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    // SAFETY: geteuid takes no argument and always succeeds.
    let user = unsafe { libc::geteuid() };
    if metadata.uid() == user && metadata.mode() & 0o077 == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        "it belongs to another account or is open to others, which `chmod go=` would end",
    ))
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn failed(action: &str, path: &Path, error: io::Error) -> SecretStoreError {
    SecretStoreError::OperationFailed(format!(
        "Layrs could not {action} its token file {}: {error}.",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const TARGET: &str = "fixture:device";

    /// The credential folder of a user, in a folder that goes with the test.
    struct User(PathBuf);

    impl User {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("layrs-credentials-{}", uuid::Uuid::new_v4())))
        }

        fn files(&self) -> PrivateFiles {
            PrivateFiles {
                folder: self.0.join("layrs/credentials"),
            }
        }
    }

    impl Drop for User {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        path.symlink_metadata().unwrap().mode() & 0o777
    }

    fn open_to_others(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_token_is_private_replaced_as_a_whole_and_forgotten() {
        let user = User::new();
        let files = user.files();
        assert_eq!(files.read(TARGET).unwrap(), None);
        files.delete(TARGET).unwrap();

        files.write(TARGET, "first").unwrap();
        // What a crash left between the writing and the renaming of a token.
        std::fs::write(files.path(TARGET).with_extension("new"), "unfinished").unwrap();
        files.write(TARGET, "second").unwrap();
        assert_eq!(files.read(TARGET).unwrap().as_deref(), Some("second"));
        assert_eq!(mode(&files.folder), 0o700);
        assert_eq!(mode(&files.path(TARGET)), 0o600);
        assert_eq!(std::fs::read_dir(&files.folder).unwrap().count(), 1);

        files.delete(TARGET).unwrap();
        assert_eq!(files.read(TARGET).unwrap(), None);
        assert_eq!(std::fs::read_dir(&files.folder).unwrap().count(), 0);
    }

    #[test]
    fn a_token_others_can_open_is_refused_until_the_next_sign_in() {
        let user = User::new();
        let files = user.files();
        files.write(TARGET, "exposed").unwrap();
        open_to_others(&files.path(TARGET), 0o640);
        let error = files.read(TARGET).unwrap_err().to_string();
        assert!(error.contains("open to others"), "{error}");
        assert!(!error.contains("exposed"), "{error}");
        files.write(TARGET, "renewed").unwrap();
        assert_eq!(files.read(TARGET).unwrap().as_deref(), Some("renewed"));

        open_to_others(&files.folder, 0o750);
        assert!(files.read(TARGET).is_err());
        assert!(files.write(TARGET, "never written").is_err());
        assert!(files.delete(TARGET).is_err());
        assert!(files.holds_token(TARGET));
    }

    #[test]
    fn a_link_is_never_followed() {
        let user = User::new();
        let files = user.files();
        files.write(TARGET, "own").unwrap();
        let elsewhere = user.0.join("elsewhere");
        std::fs::rename(files.path(TARGET), &elsewhere).unwrap();
        symlink(&elsewhere, files.path(TARGET)).unwrap();
        assert!(files.read(TARGET).is_err());
        files.write(TARGET, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "own");

        let folder = user.0.join("folder");
        std::fs::rename(&files.folder, &folder).unwrap();
        symlink(&folder, &files.folder).unwrap();
        assert!(files.read(TARGET).is_err());
        assert!(files.write(TARGET, "never written").is_err());
    }
}
