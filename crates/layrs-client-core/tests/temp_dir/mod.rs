//! A folder of its own for one test: removed at the end, kept when it fails.
#![allow(dead_code)]
use std::{
    fs,
    ops::Deref,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::UNIX_EPOCH,
};

pub struct TempDir(pub PathBuf, bool);
impl TempDir {
    /// The test fails if the folder cannot be removed at its end.
    pub fn new(label: &str) -> Self {
        Self::create(label, true)
    }
    /// The same, whether or not the folder can be removed.
    pub fn best_effort(label: &str) -> Self {
        Self::create(label, false)
    }
    fn create(label: &str, removable: bool) -> Self {
        // Tests run in parallel: the clock alone can repeat, a counter cannot.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "layrs-{label}-{}-{}-{}",
            std::process::id(),
            UNIX_EPOCH.elapsed().unwrap().as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path, removable)
    }
    pub fn directory(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).unwrap();
        path
    }
}
impl Deref for TempDir {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}
impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("preserved {}", self.0.display());
            return;
        }
        let removed = fs::remove_dir_all(&self.0);
        if self.1 {
            removed.unwrap();
        }
    }
}
