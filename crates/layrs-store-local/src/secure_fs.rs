//! Pinned, directory-relative filesystem operations used by CAS publication.

use layrs_core::scm::refuse_metadata;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::{
    collections::BTreeMap,
    os::unix::fs::MetadataExt,
    time::{Duration, SystemTime},
};

mod directory_move;
mod leaf;
mod privacy;
pub(crate) use leaf::PinnedLeaf;
#[cfg(target_os = "linux")]
pub(crate) use platform::exists_without_links;
#[cfg(unix)]
pub(crate) use platform::rename_to_free;
pub use privacy::private_spool_file;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    volume: u64,
    file: u64,
}

impl FileIdentity {
    #[cfg(unix)]
    fn from_metadata(metadata: &Metadata) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            volume: metadata.dev(),
            file: metadata.ino(),
        })
    }
}

/// The identity of what `path` names (a link: its own), without opening it.
/// `None` where only an open handle tells it.
pub(crate) fn path_identity(path: &Path) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        FileIdentity::from_metadata(&std::fs::symlink_metadata(path).ok()?).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

const METADATA: [&str; 2] = [".git", ".layrs"];

#[derive(Debug)]
pub(crate) struct PinnedDirectory {
    file: File,
    identity: FileIdentity,
    display_path: PathBuf,
}

#[derive(Debug)]
pub(crate) struct PinnedFile {
    file: File,
    parent: File,
    parent_identity: FileIdentity,
    identity: FileIdentity,
    // Unix renames and unlinks relative to the pinned parent descriptor.
    #[cfg(unix)]
    name: std::ffi::OsString,
}

impl PinnedDirectory {
    #[cfg(any(unix, test))]
    pub(crate) fn duplicate_handle(&self) -> io::Result<File> {
        self.file.try_clone()
    }
    pub(crate) fn same_volume(&self, other: &Self) -> bool {
        self.identity.volume == other.identity.volume
    }
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let pinned = Self::open_components(path)?;
        pinned.verify_path_identity()?;
        Ok(pinned)
    }

    // Used by both initial opening and revalidation: opening only the last
    // component would follow an intermediate Windows junction before testing it.
    fn open_components(path: &Path) -> io::Result<Self> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        #[cfg(target_os = "linux")]
        if let Some(file) = platform::open_directory_without_links(&absolute) {
            return Self::from_opened(file, absolute);
        }
        let mut components = absolute.components();
        let mut anchor = PathBuf::new();
        if let Some(Component::Prefix(prefix)) = components.clone().next() {
            anchor.push(prefix.as_os_str());
            components.next();
        }
        if matches!(components.clone().next(), Some(Component::RootDir)) {
            anchor.push(std::path::MAIN_SEPARATOR.to_string());
            components.next();
        }
        if anchor.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "pinned directory path has no filesystem root: {}",
                    path.display()
                ),
            ));
        }

        let mut pinned = Self::from_opened(open_directory_path(&anchor)?, anchor)?;
        for component in components {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => pinned = pinned.open_child_for_traversal(name)?,
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("pinned directory path is not lexical: {}", path.display()),
                    ));
                }
            }
        }
        Ok(pinned)
    }

    pub(crate) fn open_child(&self, name: &OsStr) -> io::Result<Self> {
        self.open_child_with_access(name, true)
    }

    pub(crate) fn open_child_for_traversal(&self, name: &OsStr) -> io::Result<Self> {
        self.open_child_with_access(name, false)
    }

    /// For a caller that names what it cannot open.
    pub(crate) fn open_listed_child(&self, name: &OsStr, writable: bool) -> io::Result<Self> {
        validate_name(name)?;
        let file = platform::open_directory_at(&self.file, name, false, writable)?;
        self.refuse_alias(name, &file)?;
        Self::from_opened(file, self.display_path.join(name))
    }

    fn open_child_with_access(&self, name: &OsStr, writable: bool) -> io::Result<Self> {
        self.open_listed_child(name, writable)
            .map_err(|error| unopened(&self.display_path.join(name), error))
    }

    fn from_opened(file: File, display_path: PathBuf) -> io::Result<Self> {
        let metadata = file.metadata()?;
        validate_directory_metadata(&display_path, &metadata)?;
        Ok(Self {
            #[cfg(unix)]
            identity: FileIdentity::from_metadata(&metadata)?,
            #[cfg(not(unix))]
            identity: file_identity(&file)?,
            file,
            display_path,
        })
    }

    pub(crate) fn ensure_child(&self, name: &OsStr) -> io::Result<Self> {
        let child = self.ensure_child_unsynced(name)?;
        self.sync()?;
        child.sync()?;
        Ok(child)
    }

    /// As `ensure_child` without its two directory syncs: the caller makes
    /// the creation durable later (a CAS batch syncs every directory it
    /// touched, or flushes the NTFS journal, before its metadata commits).
    pub(crate) fn ensure_child_unsynced(&self, name: &OsStr) -> io::Result<Self> {
        validate_name(name)?;
        let file = platform::open_directory_at(&self.file, name, true, true)?;
        self.refuse_alias(name, &file)?;
        Self::from_opened(file, self.display_path.join(name))
    }

    /// As `create_new_child` without its syncs and path check: the caller
    /// binds the result later (one enumeration per directory) and syncs every
    /// created directory before relying on it.
    pub(crate) fn create_new_child_unsynced(&self, name: &OsStr) -> io::Result<Self> {
        validate_name(name)?;
        let file = platform::create_new_directory_at(&self.file, name)?;
        let display_path = self.display_path.join(name);
        validate_directory_metadata(&display_path, &file.metadata()?)?;
        Ok(Self {
            identity: file_identity(&file)?,
            file,
            display_path,
        })
    }

    /// Create a new directory relative to this pinned parent; never adopt a
    /// colliding entry, even when it is already a regular directory.
    pub(crate) fn create_new_child(&self, name: &OsStr) -> io::Result<Self> {
        validate_name(name)?;
        self.verify_path_identity()?;
        let file = platform::create_new_directory_at(&self.file, name)?;
        let display_path = self.display_path.join(name);
        validate_directory_metadata(&display_path, &file.metadata()?)?;
        let child = Self {
            identity: file_identity(&file)?,
            file,
            display_path,
        };
        child.sync()?;
        self.sync()?;
        child.verify_path_identity()?;
        Ok(child)
    }

    pub(crate) fn create_file(&self, name: &OsStr) -> io::Result<PinnedFile> {
        validate_name(name)?;
        let file = platform::create_file_at(&self.file, name)?;
        self.wrap_file(name, file)
    }

    /// As `create_file`, and on Windows the handle denies every other writer
    /// while it is open (`is_at` + unchanged metadata then prove the bytes).
    pub(crate) fn create_file_denying_writers(&self, name: &OsStr) -> io::Result<PinnedFile> {
        #[cfg(windows)]
        {
            validate_name(name)?;
            let file = platform::create_file_denying_writers_at(&self.file, name)?;
            self.wrap_file(name, file)
        }
        #[cfg(not(windows))]
        {
            self.create_file(name)
        }
    }

    /// Exclusive creation of a file that is never moved, returning the bare
    /// handle (no identity query, no parent handle copy). On Windows the
    /// handle shares reading only: while it is open no one else can write,
    /// rename, replace or delete the file. Exclusive creation of a regular
    /// non-directory file already proves what `wrap_file` would check.
    pub(crate) fn create_file_held_lean(&self, name: &OsStr) -> io::Result<File> {
        validate_name(name)?;
        #[cfg(windows)]
        {
            platform::create_file_held_at(&self.file, name)
        }
        #[cfg(not(windows))]
        {
            platform::create_file_at(&self.file, name)
        }
    }

    pub(crate) fn open_file(&self, name: &OsStr) -> io::Result<PinnedFile> {
        validate_name(name)?;
        let file = platform::open_file_at(&self.file, name)?;
        self.refuse_alias(name, &file)?;
        self.wrap_file(name, file)
    }

    /// Opens an existing regular file only to read it: its handle, identity
    /// and metadata, without the parent handle a `PinnedFile` keeps to move
    /// or remove the file.
    pub(crate) fn open_to_read(&self, name: &OsStr) -> io::Result<(File, FileIdentity, Metadata)> {
        validate_name(name)?;
        let file = platform::open_file_at(&self.file, name)?;
        let metadata = file.metadata()?;
        validate_file_metadata(&self.display_path.join(name), &metadata)?;
        #[cfg(unix)]
        let identity = FileIdentity::from_metadata(&metadata)?;
        #[cfg(not(unix))]
        let identity = file_identity(&file)?;
        Ok((file, identity, metadata))
    }

    /// Read-only input does not need the DELETE right used by CAS mutations.
    #[cfg(windows)]
    pub(crate) fn open_readonly_file(&self, name: &OsStr) -> io::Result<PinnedFile> {
        validate_name(name)?;
        let file = platform::open_readonly_file_at(&self.file, name)?;
        self.wrap_file(name, file)
    }

    /// Hold existing bytes against ordinary Windows write/delete opens until
    /// the returned handle is dropped. Conflicting existing handles refuse.
    #[cfg(windows)]
    pub(crate) fn open_immutable_file(&self, name: &OsStr) -> io::Result<PinnedFile> {
        validate_name(name)?;
        self.verify_path_identity()?;
        let file = platform::open_immutable_file_at(&self.file, name)?;
        self.wrap_file(name, file)
    }

    /// The path this directory was pinned at (for listings; every change
    /// goes through the pinned handle).
    pub(crate) fn display_path(&self) -> &Path {
        &self.display_path
    }

    /// The identity of what this folder holds as `name`, if it does.
    pub(crate) fn held(&self, name: &OsStr) -> io::Result<Option<FileIdentity>> {
        validate_name(name)?;
        match platform::open_any_at(&self.file, name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            found => file_identity(&found?).map(Some),
        }
    }

    /// The nearest folder that holds `name`, from this one up. Each is opened from
    /// the one below it, and must hold it under the name that its path gives: once a
    /// folder has moved, the one found further up may be another project.
    pub(crate) fn nearest_with(mut self, name: &str) -> io::Result<Option<Self>> {
        while self.held(name.as_ref())?.is_none() {
            let path = &self.display_path;
            let (Some(above), Some(own)) = (path.parent(), path.file_name()) else {
                return Ok(None);
            };
            // Windows opens no `..`: the folder at the path, or an error if none is there.
            let file = if cfg!(windows) {
                open_directory_path(above)?
            } else {
                platform::open_any_at(&self.file, "..".as_ref())?
            };
            let parent = Self::from_opened(file, above.to_path_buf())?;
            if parent.held(own)? != Some(self.identity) {
                return Err(moved(path));
            }
            self = parent;
        }
        Ok(Some(self))
    }

    /// Refuses `opened` when the disk opened the real `.git` or `.layrs` of this
    /// folder by another `name`. Only a name that the rule refuses can do that, or
    /// one that holds a `~`, as every short name that a disk makes up does.
    fn refuse_alias(&self, name: &OsStr, opened: &File) -> io::Result<()> {
        let is_suspect = |name: &str| {
            !METADATA.iter().any(|real| name.eq_ignore_ascii_case(real))
                && (name.contains('~') || refuse_metadata(name).is_err())
        };
        if !name.to_str().is_some_and(is_suspect) {
            return Ok(());
        }
        let opened = file_identity(opened)?;
        for real in METADATA {
            if self.held(real.as_ref())? == Some(opened) {
                let path = self.display_path.join(name);
                return Err(io::Error::other(format!(
                    "this disk opens `{real}` under the name {}: Layrs neither reads nor writes there",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn unlink_file(&self, name: &OsStr) -> io::Result<()> {
        validate_name(name)?;
        platform::unlink_name_at(&self.file, name)
    }

    /// Remove one empty directory through its pinned parent. Never recursive,
    /// never follows a symlink/reparse point and never deletes a regular file.
    pub(crate) fn remove_empty_child(&self, name: &OsStr) -> io::Result<()> {
        validate_name(name)?;
        self.verify_path_identity()?;
        platform::remove_empty_directory_at(&self.file, name)?;
        self.sync()
    }

    /// As `remove_empty_child`, without syncing the parent (a removal a crash
    /// may undo: a leftover empty folder is swept later).
    pub(crate) fn remove_empty_child_unsynced(&self, name: &OsStr) -> io::Result<()> {
        validate_name(name)?;
        self.verify_path_identity()?;
        platform::remove_empty_directory_at(&self.file, name)
    }

    /// Deletes what is inside this folder, through it, never following a link: a
    /// folder that took its path since only lends names to look for. The files
    /// changed from `since` on, a time since the epoch, stay, unless they have a name
    /// elsewhere; answers whether there is none. `unlinked`: those that this changed
    /// by the loss of a name, with when.
    #[cfg(unix)]
    fn empty(&self, since: Duration, unlinked: &mut Unlinked) -> io::Result<bool> {
        let mut is_empty = true;
        for entry in fs::read_dir(&self.display_path)? {
            let entry = entry?;
            let name = entry.file_name();
            let mut remove = || -> io::Result<bool> {
                let file = platform::open_any_at(&self.file, &name)?;
                let found = file.metadata()?;
                if found.is_dir() {
                    drop(file); // not one more at each level
                    let child = self.open_child(&name)?;
                    if !child.empty(since, unlinked)? {
                        return Ok(false);
                    }
                    platform::remove_empty_directory_at(&self.file, &name)?;
                } else {
                    let (id, changed) = ((found.dev(), found.ino()), changed_at(&found));
                    let written = found.modified()?;
                    let is_ours = unlinked.get(&id) == Some(&(changed, written));
                    let is_late = is_since(changed, since) && !is_ours;
                    let is_last_name = found.nlink() == 1;
                    if is_late && is_last_name {
                        return Ok(false);
                    }
                    self.unlink_file(&name)?;
                    if !is_late && !is_last_name {
                        // `written` was read before: a write meanwhile is not ours.
                        unlinked.insert(id, (changed_at(&file.metadata()?), written));
                    }
                }
                Ok(true)
            };
            match remove() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                removed => is_empty &= removed?,
            }
        }
        Ok(is_empty)
    }

    pub(crate) fn existing_parent(
        &self,
        relative: &Path,
    ) -> io::Result<(Self, std::ffi::OsString)> {
        let mut components = relative.components().peekable();
        let mut directory = self.try_clone()?;
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "noncanonical relative path",
                ));
            };
            if components.peek().is_none() {
                directory.verify_path_identity()?;
                return Ok((directory, name.to_os_string()));
            }
            directory = directory.open_child_for_traversal(name)?;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no leaf",
        ))
    }

    /// `open_relative_file` for a caller that only reads the bytes.
    pub(crate) fn open_relative_for_read(&self, relative: &Path) -> io::Result<File> {
        #[cfg(target_os = "linux")]
        if let Some(file) = platform::open_file_below(&self.file, relative) {
            validate_file_metadata(&self.display_path.join(relative), &file.metadata()?)?;
            return Ok(file);
        }
        self.open_relative_file(relative).map(|pinned| pinned.file)
    }

    pub(crate) fn open_relative_file(&self, relative: &Path) -> io::Result<PinnedFile> {
        let mut components = relative.components().peekable();
        let mut directory = self.try_clone()?;
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "file path contains a non-normal component",
                ));
            };
            if components.peek().is_none() {
                return directory.open_file(name);
            }
            directory = directory.open_child_for_traversal(name)?;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file path has no file name",
        ))
    }

    fn wrap_file(&self, name: &OsStr, file: File) -> io::Result<PinnedFile> {
        let metadata = file.metadata()?;
        validate_file_metadata(&self.display_path.join(name), &metadata)?;
        Ok(PinnedFile {
            identity: file_identity(&file)?,
            file,
            parent: self.file.try_clone()?,
            parent_identity: self.identity,
            #[cfg(unix)]
            name: name.to_os_string(),
        })
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        let _span = crate::perf::span("fs.dir_sync");
        sync_directory_handle(&self.file)
    }

    pub(crate) fn identity_token(&self) -> String {
        format!(
            "fs:v1:{:016x}:{:016x}",
            self.identity.volume, self.identity.file
        )
    }

    pub(crate) fn identity(&self) -> FileIdentity {
        self.identity
    }

    pub(crate) fn verify_path_identity(&self) -> io::Result<()> {
        let _span = crate::perf::span("fs.verify_path_identity");
        #[cfg(windows)]
        if self.final_path_matches_display() {
            return Ok(());
        }
        let reopened = Self::open_components(&self.display_path)?;
        if reopened.identity != self.identity {
            return Err(identity_changed(&self.display_path));
        }
        Ok(())
    }

    /// Fast exact form of the path check, for the identity question the walk
    /// answers. The filesystem builds a handle's normalized NT path from the
    /// pinned object's real parent chain on its volume device, with every
    /// link resolved. `display_path`'s drive letter is resolved to its device
    /// in the caller's own DosDevices namespace (as the walk resolves it,
    /// session-local definitions included). If device + remainder equals that
    /// NT path exactly, each display component names a real directory of the
    /// chain: a symlink, junction or mount point at any component would make
    /// the chain differ, and an entry name is unique in its parent. So the
    /// walk reaches this very object. The object itself must also carry no
    /// reparse point and not be pending deletion, which the walk refuses.
    /// Divergence kept: a non-link reparse tag (cloud files, ProjFS) set on an
    /// ancestor after pinning does not redirect the chain and is not rechecked
    /// here; the walk's refusal of it is policy, checked when pinning. Any
    /// other difference (8.3 names, case, UNC, subst, moved or replaced
    /// component, API failure) falls back to the full walk.
    #[cfg(windows)]
    fn final_path_matches_display(&self) -> bool {
        handle_is_at(&self.file, &self.display_path)
    }

    pub(crate) fn components_to_parent(
        &self,
        relative: &Path,
    ) -> io::Result<(Self, std::ffi::OsString)> {
        self.components_to_parent_with(relative, true)
    }

    /// `components_to_parent`; with `synced` false, each directory is
    /// ensured without its syncs (`ensure_child_unsynced`): the caller makes
    /// every directory it created durable later (one barrier on an NTFS
    /// volume, whose journal orders directory updates).
    pub(crate) fn components_to_parent_with(
        &self,
        relative: &Path,
        synced: bool,
    ) -> io::Result<(Self, std::ffi::OsString)> {
        let mut components = relative.components().peekable();
        let mut directory = self.try_clone()?;
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "CAS path contains a non-normal component",
                ));
            };
            if components.peek().is_none() {
                return Ok((directory, name.to_os_string()));
            }
            directory = if synced {
                directory.ensure_child(name)?
            } else {
                directory.ensure_child_unsynced(name)?
            };
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CAS target has no file name",
        ))
    }

    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            identity: self.identity,
            display_path: self.display_path.clone(),
        })
    }
}

impl PinnedFile {
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    pub(crate) fn identity_token(&self) -> String {
        format!(
            "fs:v1:{:016x}:{:016x}",
            self.identity.volume, self.identity.file
        )
    }

    /// Whether this open file is, right now, the plain (no reparse point,
    /// not deleting) object `path` names, by the exact check of
    /// `verify_path_identity`'s fast path. False on any doubt or on other
    /// platforms: callers then fall back to opening and reading by path.
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        #[cfg(windows)]
        {
            handle_is_at(&self.file, path)
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            false
        }
    }

    pub(crate) fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(crate) fn same_file(&self, other: &Self) -> bool {
        self.identity == other.identity
    }

    pub(crate) fn verify_parent(&self) -> io::Result<()> {
        if file_identity(&self.parent)? != self.parent_identity {
            return Err(io::Error::other("pinned parent directory identity changed"));
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn hard_link_to(
        &self,
        destination: &PinnedDirectory,
        name: &OsStr,
    ) -> io::Result<bool> {
        validate_name(name)?;
        platform::hard_link_at(self, &destination.file, name)
    }

    #[cfg(any(windows, unix))]
    pub(crate) fn rename_to(
        &self,
        destination: &PinnedDirectory,
        name: &OsStr,
    ) -> io::Result<bool> {
        validate_name(name)?;
        platform::rename_at(self, &destination.file, name)
    }

    pub(crate) fn unlink(&self) -> io::Result<()> {
        platform::unlink_file(self)
    }

    pub(crate) fn sync_parent(&self) -> io::Result<()> {
        sync_directory_handle(&self.parent)
    }
}

/// Exact handle-to-path check (see `verify_path_identity`): the handle's
/// normalized NT path, built from the object's real parent chain with links
/// resolved, must equal `path`'s drive device (resolved in the caller's own
/// DosDevices namespace) plus its remainder, and the object itself must carry
/// no reparse point and not be pending deletion. Then walking `path` reaches
/// this very object: a link, junction or mount point at any component would
/// change the chain, and an entry name is unique in its parent. Divergence
/// kept from the component walk: a non-link reparse tag (cloud files, ProjFS)
/// set on an ancestor after pinning does not redirect the chain and is not
/// rechecked here; the walk's refusal of it is policy, checked when pinning.
/// Any other difference (8.3 names, case, UNC, subst, moved or replaced
/// component, API failure) returns false.
#[cfg(windows)]
fn handle_is_at(file: &File, path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    if !platform::plain_live_object(file).unwrap_or(false) {
        return false;
    }
    let Ok(actual) = platform::final_path(file) else {
        return false;
    };
    const BACKSLASH: u16 = 0x5c;
    const VERBATIM: [u16; 4] = [BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];
    let display = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let display = display.strip_prefix(&VERBATIM[..]).unwrap_or(&display);
    if display.len() < 3
        || !(display[0] < 128 && (display[0] as u8).is_ascii_alphabetic())
        || display[1] != b':' as u16
        || display[2] != BACKSLASH
    {
        return false;
    }
    let Ok(mut expected) = platform::dos_device(&display[..2]) else {
        return false;
    };
    expected.extend_from_slice(&display[2..]);
    actual == expected
}

/// Creation and last write times (FILETIME intervals) and attributes of an
/// open file, in one request.
#[cfg(windows)]
pub(crate) fn basic_times(file: &File) -> io::Result<(i64, i64, u32)> {
    platform::basic_times(file)
}

/// Files by device and number, each with when it last changed, and when its content
/// did.
#[cfg(unix)]
type Unlinked = BTreeMap<(u64, u64), (Duration, SystemTime)>;

/// No program can set this time back, as it can that of the content.
#[cfg(unix)]
fn changed_at(found: &Metadata) -> Duration {
    Duration::new(found.ctime() as u64, found.ctime_nsec() as u32)
}

/// Whether a change recorded at `changed` may have come from `since` on: some
/// volumes keep whole seconds.
#[cfg(unix)]
fn is_since(changed: Duration, since: Duration) -> bool {
    let is_whole = changed.subsec_nanos() == 0;
    changed >= since || is_whole && changed.as_secs() == since.as_secs()
}

/// Deletes what is inside the folder of `identity` at `path`, which stays, but
/// the files changed there from `since` on, a time since the epoch: answers whether
/// there is none.
/// `None`, with nothing deleted, if another folder is there.
#[cfg(unix)]
pub fn empty_folder(path: &Path, identity: &str, since: Duration) -> io::Result<Option<bool>> {
    let folder = PinnedDirectory::open(path)?;
    if folder.identity_token() != identity {
        return Ok(None);
    }
    folder.empty(since, &mut Unlinked::new()).map(Some)
}

/// The failure to open `path`, which says of a link that it is not followed.
pub(crate) fn unopened(path: &Path, error: io::Error) -> io::Error {
    let is_link = fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink());
    let path = path.display();
    io::Error::new(
        error.kind(),
        if is_link {
            format!(
                "{path} is a link, which Layrs does not follow: put what it leads to in its place"
            )
        } else {
            format!("open {path}: {error}")
        },
    )
}

fn validate_name(name: &OsStr) -> io::Result<()> {
    let mut components = Path::new(name).components();
    if matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected one normal path component, got {name:?}"),
        ))
    }
}

fn validate_directory_metadata(path: &Path, metadata: &Metadata) -> io::Result<()> {
    if metadata.file_type().is_symlink() || metadata_has_reparse_point(metadata) {
        return Err(reparse_error(path));
    }
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected directory at {}", path.display()),
        ));
    }
    Ok(())
}

fn validate_file_metadata(path: &Path, metadata: &Metadata) -> io::Result<()> {
    if metadata.file_type().is_symlink() || metadata_has_reparse_point(metadata) {
        return Err(reparse_error(path));
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected regular file at {}", path.display()),
        ));
    }
    Ok(())
}

fn metadata_has_reparse_point(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x0000_0400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

fn reparse_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "pinned path is a symlink or reparse point: {}",
            path.display()
        ),
    )
}

fn identity_changed(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("pinned path identity changed: {}", path.display()),
    )
}

fn file_identity(file: &File) -> io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        FileIdentity::from_metadata(&file.metadata()?)
    }
    #[cfg(windows)]
    {
        platform::file_identity(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pinned filesystem identities are unsupported on this platform",
        ))
    }
}

/// What was at `path` is no longer there.
pub(crate) fn moved(path: &Path) -> io::Error {
    let path = path.display();
    io::Error::other(format!(
        "{path} moved or was deleted while the command started: run it again"
    ))
}

fn open_directory_path(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.read(true);
        options.custom_flags(platform::DIRECTORY_OPEN_FLAGS);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options
            .access_mode(0x0000_0020 | 0x0000_0080 | 0x0010_0000)
            .share_mode(0x0000_0007)
            .custom_flags(0x0200_0000 | 0x0020_0000);
    }
    #[cfg(not(any(unix, windows)))]
    {
        options.read(true);
    }
    options.open(path)
}

fn sync_directory_handle(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
#[path = "secure_fs/unix.rs"]
mod platform;

/// Raises this process's soft limit on open files to its hard limit, once
/// (Unix; as many tools do). Best effort; Windows has no such low limit.
pub(crate) fn raise_open_file_limit() {
    #[cfg(unix)]
    {
        static RAISED: std::sync::Once = std::sync::Once::new();
        RAISED.call_once(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: getrlimit writes one rlimit through a valid pointer.
            if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
                return;
            }
            if limit.rlim_max > limit.rlim_cur {
                let raised = libc::rlimit {
                    rlim_cur: limit.rlim_max,
                    rlim_max: limit.rlim_max,
                };
                // SAFETY: setrlimit reads one rlimit through a valid pointer.
                unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) };
            }
        });
    }
}

/// Sizes the descriptor table of this process for 256 descriptors. In a
/// process with threads, Linux waits for an RCU grace period, 10 to 20 ms,
/// each time the table grows (past 64, 128, then 256): call this before the
/// first thread. Best effort.
pub fn reserve_descriptors() {
    #[cfg(target_os = "linux")]
    // SAFETY: neither call takes a pointer, and the descriptor closed is the
    // duplicate just made.
    unsafe {
        let duplicate = libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 255);
        if duplicate >= 0 {
            libc::close(duplicate);
        }
    }
}

/// Sets the mmap and trim thresholds of glibc to 8 and 16 MiB. Otherwise it gives
/// each chunk of a large file (1 MiB) back to the system once read, and faults in
/// as much for the next one. The process then keeps some MiB more: for a program
/// that ends with its command, not for one that stays, as the desktop does. Call
/// this before the first thread. Best effort.
pub fn keep_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: neither call takes a pointer.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 8 << 20);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 16 << 20);
    }
}

/// Windows hands every inheritable handle of this process to a child it
/// spawns, including this process's own stdout/stderr pipes. A long-lived
/// child (a VFS host, a detached purge or maintenance) would then hold its
/// caller's pipes open, and a caller waiting for end of output (a script, an
/// agent's shell tool) would wait as long as that child lives. Our own
/// standard handles are made non-inheritable before such a spawn; the child
/// gets its own.
pub fn keep_standard_handles_private() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        for handle in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            if !handle.is_null() {
                // SAFETY: a standard handle of this process, not null.
                unsafe { SetHandleInformation(handle as _, HANDLE_FLAG_INHERIT, 0) };
            }
        }
    }
}

#[cfg(test)]
mod directory_capability_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn one_call_opening_refuses_a_link_at_every_component() {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("layrs-links-{}", std::process::id()));
        std::fs::create_dir_all(root.join("real/child")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert!(exists_without_links(&root.join("real/child")));
        assert!(platform::open_directory_without_links(&root.join("real/child")).is_some());
        for refused in [
            "link",
            "link/",
            "link/child",
            "real/../real/child",
            "absent",
        ] {
            let path = root.join(refused);
            assert!(!exists_without_links(&path), "{refused}");
            assert!(
                platform::open_directory_without_links(&path).is_none(),
                "{refused}"
            );
            assert!(PinnedDirectory::open(&path).is_err(), "{refused}");
        }
        std::fs::write(root.join("real/child/file"), b"bytes").unwrap();
        std::os::unix::fs::symlink("file", root.join("real/child/alias")).unwrap();
        let pinned = PinnedDirectory::open(&root).unwrap();
        let below = |path: &str| platform::open_file_below(&pinned.file, Path::new(path));
        assert!(below("real/child/file").is_some());
        for refused in [
            "link/child/file",
            "real/child/alias",
            "real/../real/child/file",
            "/etc/passwd",
            "real/child/absent",
        ] {
            assert!(below(refused).is_none(), "{refused}");
            assert!(
                pinned.open_relative_for_read(Path::new(refused)).is_err(),
                "{refused}"
            );
        }
        // A directory opens for reading, and is refused as it is by the walk.
        assert!(
            pinned
                .open_relative_for_read(Path::new("real/child"))
                .is_err()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn emptying_a_folder_never_touches_the_one_that_took_its_path() {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("layrs-empty-{}", std::process::id()));
        let (path, moved) = (root.join("folder"), root.join("moved"));
        let fill = || {
            fs::create_dir_all(path.join("sub")).unwrap();
            fs::write(path.join("sub/file"), b"bytes").unwrap();
            std::os::unix::fs::symlink(&root, path.join("link")).unwrap();
        };
        fill();
        let folder = PinnedDirectory::open(&path).unwrap();
        fs::rename(&path, &moved).unwrap();
        fill();
        let (later, before) = (Duration::MAX, Duration::ZERO);
        // The other name is that of the file which is not to be deleted.
        fs::hard_link(path.join("sub/file"), root.join("lent")).unwrap();
        assert!(!folder.empty(before, &mut Unlinked::new()).unwrap());
        assert!(moved.join("sub/file").exists());
        fs::remove_file(root.join("lent")).unwrap();
        assert!(folder.empty(later, &mut Unlinked::new()).unwrap());
        assert_eq!(fs::read(path.join("sub/file")).unwrap(), b"bytes");
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);

        let other = empty_folder(&path, &folder.identity_token(), later);
        assert_eq!(other.unwrap(), None);
        let identity = PinnedDirectory::open(&path).unwrap().identity_token();
        // Files written since then stay.
        let kept = empty_folder(&path, &identity, before);
        assert_eq!(kept.unwrap(), Some(false));
        assert!(path.join("sub/file").exists());
        let emptied = empty_folder(&path, &identity, later);
        assert_eq!(emptied.unwrap(), Some(true));
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);

        // One that lost its other name to this goes, unless it was written after.
        let folder = PinnedDirectory::open(&path).unwrap();
        let (one, other) = (path.join("one"), root.join("other"));
        fs::write(&other, b"bytes").unwrap();
        fs::hard_link(&other, &one).unwrap();
        fs::remove_file(&other).unwrap();
        let found = fs::metadata(&one).unwrap();
        let id = (found.dev(), found.ino());
        let (changed, written) = (changed_at(&found), found.modified().unwrap());
        for times in [(before, written), (changed, SystemTime::UNIX_EPOCH)] {
            let mut unlinked = Unlinked::from([(id, times)]);
            assert!(!folder.empty(before, &mut unlinked).unwrap());
        }
        let mut unlinked = Unlinked::from([(id, (changed, written))]);
        assert!(folder.empty(before, &mut unlinked).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A second link to `.git`, which can be a file or a symbolic link, stands for a
    /// disk that opens it by another name.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_metadata_is_not_opened_by_another_name() {
        let root = std::env::temp_dir().join(format!("layrs-alias-{}", std::process::id()));
        for link in [false, true] {
            fs::create_dir(&root).unwrap();
            for name in [".git", "git~2", "notes~1"] {
                if link {
                    std::os::unix::fs::symlink(name, root.join(name)).unwrap();
                } else {
                    fs::write(root.join(name), name).unwrap();
                }
            }
            fs::hard_link(root.join(".git"), root.join("git~1")).unwrap();
            let folder = PinnedDirectory::open(&root).unwrap();
            // The folder that is held open is asked, wherever it is by now.
            let moved = root.with_extension("moved");
            fs::rename(&root, &moved).unwrap();
            for name in [".git", "git~2", "notes~1"] {
                folder.open_leaf(name.as_ref()).unwrap();
            }
            let refused = folder.open_leaf("git~1".as_ref()).err().unwrap();
            assert!(refused.to_string().contains("opens `.git`"), "{refused}");
            fs::remove_dir_all(&moved).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_time_in_whole_seconds_is_that_of_the_whole_second() {
        let since = Duration::from_millis(10_500);
        for (changed, expected) in [
            (10_499, false),
            (10_500, true),
            (10_000, true),
            (9_000, false),
        ] {
            let changed = Duration::from_millis(changed);
            assert_eq!(is_since(changed, since), expected, "{changed:?}");
        }
    }

    #[test]
    fn exclusive_child_creation_preserves_collisions_and_readonly_open_does_not_create() {
        let path = std::env::temp_dir().join(format!(
            "layrs-directory-capability-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        {
            let parent = PinnedDirectory::open(&path).unwrap();
            assert_eq!(
                parent
                    .open_private_child("absent".as_ref())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
            assert!(!path.join("absent").exists());
            assert_eq!(
                parent
                    .open_private_child_for_write("absent".as_ref())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
            assert!(!path.join("absent").exists());
            let private = parent.ensure_private_child("private".as_ref()).unwrap();
            fs::write(path.join("private/valuable"), b"private bytes").unwrap();
            let reopened = parent.open_private_child("private".as_ref()).unwrap();
            assert_eq!(private.identity_token(), reopened.identity_token());
            let writable = parent
                .open_private_child_for_write("private".as_ref())
                .unwrap();
            assert_eq!(private.identity_token(), writable.identity_token());
            let record = writable.create_file("new-record".as_ref()).unwrap();
            record.file().sync_all().unwrap();
            writable.sync().unwrap();
            assert_eq!(
                fs::read(path.join("private/valuable")).unwrap(),
                b"private bytes"
            );
            let child = parent.create_new_child("new".as_ref()).unwrap();
            let identity = child.identity_token();
            fs::write(path.join("new/valuable"), b"external bytes").unwrap();
            assert_eq!(
                parent.create_new_child("new".as_ref()).unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(
                parent
                    .open_child_for_traversal("new".as_ref())
                    .unwrap()
                    .identity_token(),
                identity
            );
            assert_eq!(
                fs::read(path.join("new/valuable")).unwrap(),
                b"external bytes"
            );
            assert!(
                parent
                    .duplicate_handle()
                    .unwrap()
                    .metadata()
                    .unwrap()
                    .is_dir()
            );
        }
        assert_eq!(path.parent(), Some(std::env::temp_dir().as_path()));
        fs::remove_dir_all(path).unwrap();
    }
}

#[cfg(windows)]
#[path = "secure_fs/windows.rs"]
mod platform;
