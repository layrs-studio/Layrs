use std::ffi::{CString, OsStr, c_int, c_uint};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;

use super::{FileIdentity, PinnedFile};

pub(super) const DIRECTORY_OPEN_FLAGS: c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
/// Nonblocking: a named pipe that took the place of a file is refused, not
/// waited for. Then see `reads_wait`.
const FILE_OPEN_FLAGS: c_int =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

pub(super) fn open_directory_at(
    parent: &File,
    name: &OsStr,
    create: bool,
    _writable: bool,
) -> io::Result<File> {
    let name = c_name(name)?;
    if create {
        // SAFETY: the parent fd is live and `name` is NUL-terminated.
        let result = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
    }
    open_at(parent.as_raw_fd(), &name, DIRECTORY_OPEN_FLAGS, 0)
}

/// Opens the lexical absolute directory `path` in one call that refuses a
/// symlink at every component, as the walk of its components does. `None` on
/// any failure (a kernel or sandbox without `openat2` included): the walk
/// then answers, with its own errors.
pub(super) fn open_directory_without_links(path: &std::path::Path) -> Option<File> {
    open_without_links(path, DIRECTORY_OPEN_FLAGS)
}

/// Opens the file at `relative` below `directory` for reading, in one call
/// that refuses a symlink at every component; `None` as above.
pub(super) fn open_file_below(directory: &File, relative: &std::path::Path) -> Option<File> {
    use std::path::Component;
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let beneath = libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_BENEATH;
    let file = open_resolved(directory.as_raw_fd(), relative, FILE_OPEN_FLAGS, beneath)?;
    reads_wait(file).ok()
}

/// `file`, opened nonblocking: a filesystem may heed that in each read too.
fn reads_wait(file: File) -> io::Result<File> {
    // SAFETY: a live descriptor, and a command that takes an integer.
    match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) } {
        0 => Ok(file),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether `path` names an existing object no component of which, itself
/// included, is a symlink; `false` also when that is unknown. Without
/// `O_NOFOLLOW`, with which `O_PATH` would open a trailing symlink itself.
pub(crate) fn exists_without_links(path: &std::path::Path) -> bool {
    open_without_links(path, libc::O_PATH | libc::O_CLOEXEC).is_some()
}

fn open_without_links(path: &std::path::Path, flags: c_int) -> Option<File> {
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    open_resolved(libc::AT_FDCWD, path, flags, libc::RESOLVE_NO_SYMLINKS)
}

fn open_resolved(
    directory: RawFd,
    path: &std::path::Path,
    flags: c_int,
    resolve: u64,
) -> Option<File> {
    let path = c_name(path.as_os_str()).ok()?;
    // SAFETY: `open_how` is plain integers, for which zero is valid.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = flags as u64;
    how.resolve = resolve;
    // SAFETY: `path` is NUL-terminated and `how` outlives the call, which
    // reads exactly the given size of it.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            directory,
            path.as_ptr(),
            &raw const how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    // SAFETY: a non-negative result is a new owned descriptor.
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd as RawFd) })
}

pub(super) fn open_directory_for_move(parent: &File, name: &OsStr) -> io::Result<File> {
    open_directory_at(parent, name, false, false)
}

pub(super) fn create_new_directory_at(parent: &File, name: &OsStr) -> io::Result<File> {
    let name = c_name(name)?;
    // SAFETY: live parent descriptor and NUL-terminated single component.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    open_at(parent.as_raw_fd(), &name, DIRECTORY_OPEN_FLAGS, 0)
}

pub(super) fn create_file_at(parent: &File, name: &OsStr) -> io::Result<File> {
    let name = c_name(name)?;
    open_at(
        parent.as_raw_fd(),
        &name,
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0o600,
    )
}

pub(super) fn open_existing_private_directory_at(
    parent: &File,
    name: &OsStr,
    writable: bool,
) -> io::Result<File> {
    open_directory_at(parent, name, false, writable)
}

pub(super) fn open_private_directory_at(parent: &File, name: &OsStr) -> io::Result<File> {
    let name = c_name(name)?;
    // SAFETY: parent descriptor and the terminated basename remain live.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    open_at(parent.as_raw_fd(), &name, DIRECTORY_OPEN_FLAGS, 0)
}

pub(super) fn open_file_at(parent: &File, name: &OsStr) -> io::Result<File> {
    let name = c_name(name)?;
    let open = |flags| open_at(parent.as_raw_fd(), &name, flags, 0);
    match open(FILE_OPEN_FLAGS) {
        // Another process holds a lease on the file (a Samba server does): it is
        // waited for. A named pipe never answers this.
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            open(FILE_OPEN_FLAGS & !libc::O_NONBLOCK)
        }
        opened => reads_wait(opened?),
    }
}

/// Opens what has this name, whatever it is, only to ask about it: a link itself,
/// and a file that this user may not read.
pub(super) fn open_any_at(parent: &File, name: &OsStr) -> io::Result<File> {
    let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    open_at(parent.as_raw_fd(), &c_name(name)?, flags, 0)
}

/// `rename` that refuses a name already taken: the call of the standard library
/// puts a folder in place of an empty one.
pub(crate) fn rename_to_free(from: &std::path::Path, to: &std::path::Path) -> io::Result<()> {
    let [from, to] = [from, to].map(|path| c_name(path.as_os_str()));
    let (from, to) = (from?, to?);
    let (here, flags) = (libc::AT_FDCWD, libc::RENAME_NOREPLACE);
    // SAFETY: both paths are NUL-terminated and outlive the call.
    if unsafe { libc::renameat2(here, from.as_ptr(), here, to.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn rename_at(source: &PinnedFile, destination: &File, name: &OsStr) -> io::Result<bool> {
    let existing = open_file_at(&source.parent, &source.name)?;
    if FileIdentity::from_metadata(&existing.metadata()?)? != source.identity {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "file changed before rename",
        ));
    }
    let old_name = c_name(&source.name)?;
    let new_name = c_name(name)?;
    #[cfg(test)]
    RENAME_TEST_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    // SAFETY: both directory descriptors and NUL-terminated names are live.
    let result = unsafe {
        libc::renameat2(
            source.parent.as_raw_fd(),
            old_name.as_ptr(),
            destination.as_raw_fd(),
            new_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::AlreadyExists {
        Ok(true)
    } else {
        Err(error)
    }
}

#[cfg(test)]
std::thread_local! {
    pub(super) static RENAME_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn hard_link_at(
    source: &PinnedFile,
    destination: &File,
    name: &OsStr,
) -> io::Result<bool> {
    let destination_name = c_name(name)?;
    let source_name = c_name(&source.name)?;
    // SAFETY: both descriptors and both NUL-terminated names remain live.
    let result = unsafe {
        libc::linkat(
            source.parent.as_raw_fd(),
            source_name.as_ptr(),
            destination.as_raw_fd(),
            destination_name.as_ptr(),
            0,
        )
    };
    if result == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::AlreadyExists {
        Ok(true)
    } else {
        Err(error)
    }
}

pub(super) fn unlink_file(source: &PinnedFile) -> io::Result<()> {
    let current = open_file_at(&source.parent, &source.name)?;
    if FileIdentity::from_metadata(&current.metadata()?)? != source.identity {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "pending source identity changed before unlink",
        ));
    }
    let name = c_name(&source.name)?;
    // SAFETY: the parent fd is live and `name` is NUL-terminated.
    if unsafe { libc::unlinkat(source.parent.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn unlink_name_at(parent: &File, name: &OsStr) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: the parent fd is live and `name` is NUL-terminated.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn remove_empty_directory_at(parent: &File, name: &OsStr) -> io::Result<()> {
    // AT_REMOVEDIR atomically refuses regular files and symlinks. No recursive
    // deletion is performed if another writer adds a child before this call.
    let name = c_name(name)?;
    // SAFETY: the parent fd is live and `name` is NUL-terminated.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_at(directory: RawFd, name: &CString, flags: c_int, mode: c_uint) -> io::Result<File> {
    // SAFETY: `directory` is live and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(directory, name.as_ptr(), flags, mode) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `openat` returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL"))
}
