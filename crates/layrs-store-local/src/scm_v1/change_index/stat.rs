//! What a directory listing says of a file, and when it may be trusted.
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// NTFS and ReFS stamp times from the system clock (one tick is <= 16 ms).
pub(super) const FINE_MARGIN_NANOS: i64 = 100_000_000;
/// FAT keeps 2 s modification times; unknown volumes get the same margin.
pub(super) const COARSE_MARGIN_NANOS: i64 = 2_000_000_000;

/// The listing metadata that identifies one observed version of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatKey {
    pub length: u64,
    pub modified: i64,
    pub created: Option<i64>,
    pub inode: Option<u64>,
    pub changed: Option<i64>,
    pub mode: Option<u32>,
}

impl StatKey {
    /// `None` when the platform reports no modification time (never trusted).
    pub fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        if !metadata.is_file() {
            return None;
        }
        let modified = nanos(metadata.modified().ok()?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                length: metadata.len(),
                modified,
                created: None,
                inode: Some(metadata.ino()),
                changed: metadata
                    .ctime()
                    .checked_mul(1_000_000_000)
                    .and_then(|s| s.checked_add(metadata.ctime_nsec())),
                mode: Some(metadata.mode()),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                length: metadata.len(),
                modified,
                created: metadata.created().ok().and_then(nanos),
                inode: None,
                changed: None,
                mode: Some(u32::from(metadata.permissions().readonly())),
            })
        }
    }

    /// From what Windows says of a file, in a directory listing or through its
    /// handle (FILETIME values, attributes): the same key `StatKey::of` derives
    /// from that file's std metadata.
    pub fn from_listing(
        length: u64,
        last_write: i64,
        creation: i64,
        attributes: u32,
    ) -> Option<Self> {
        Some(Self {
            length,
            modified: filetime_nanos(last_write)?,
            created: Some(filetime_nanos(creation)?),
            inode: None,
            changed: None,
            mode: Some(attributes & 1),
        })
    }

    /// Whether the file's last write was old enough, when its content was read
    /// at `verified_at`, for a later write to show in this key.
    pub(in crate::scm_v1) fn settled(&self, margin_nanos: i64, verified_at: i64) -> bool {
        self.modified
            .checked_add(margin_nanos)
            .is_some_and(|limit| limit < verified_at)
    }
}

/// FILETIME (100 ns since 1601) to nanoseconds since the Unix epoch.
fn filetime_nanos(value: i64) -> Option<i64> {
    // 1601-01-01 to 1970-01-01.
    const EPOCH_DIFFERENCE: i64 = 116_444_736_000_000_000;
    value.checked_sub(EPOCH_DIFFERENCE)?.checked_mul(100)
}

/// Nanoseconds since the Unix epoch, negative before it; `None` on overflow.
pub fn nanos(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).ok(),
        Err(before) => i64::try_from(before.duration().as_nanos()).ok().map(|n| -n),
    }
}

/// The current time, for `IndexEntry::verified_at`. Take it before the
/// observation it qualifies.
pub fn now() -> i64 {
    nanos(SystemTime::now()).unwrap_or(i64::MIN)
}

/// Timestamp margin for the volume holding `root`.
pub(crate) fn margin_nanos(root: &Path) -> i64 {
    #[cfg(windows)]
    if let Some("NTFS" | "ReFS") = super::super::volume::file_system(root).as_deref() {
        return FINE_MARGIN_NANOS;
    }
    let _ = root;
    COARSE_MARGIN_NANOS
}
