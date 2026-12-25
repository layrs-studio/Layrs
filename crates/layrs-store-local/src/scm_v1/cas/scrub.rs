//! Checks every stored copy, registered or not.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasScrubIssue {
    pub path: PathBuf,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CasScrubReport {
    pub checked_objects: u64,
    pub issues: Vec<CasScrubIssue>,
}

impl CasScrubReport {
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }
}

impl NativeCas {
    /// Iteratively checks every physical object without consulting any Space
    /// admission table.
    ///
    /// The registered catalog is reread from the database now, so the Store
    /// capability this view was opened from must still hold its lock, outside
    /// any write in progress (an uncheckpointed WAL refuses).
    pub fn scrub(&self) -> CasResult<CasScrubReport> {
        reject_reparse_components(&self.objects_dir)
            .map_err(|error| io_error("validate objects directory", &self.objects_dir, error))?;
        let mut report = CasScrubReport::default();
        let mut pending = vec![self.objects_dir.clone()];
        while let Some(directory) = pending.pop() {
            let entries = fs::read_dir(&directory)
                .map_err(|error| io_error("read CAS directory", &directory, error))?;
            for entry in entries {
                let entry = entry.map_err(|error| io_error("read CAS entry", &directory, error))?;
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .map_err(|error| io_error("inspect CAS entry", &path, error))?;
                if file_type.is_dir() {
                    // Packs are verified record by record below.
                    if path != self.objects_dir.join(PACKS_DIR) {
                        pending.push(path);
                    }
                    continue;
                }
                report.checked_objects += 1;
                if !file_type.is_file() {
                    report.issues.push(CasScrubIssue {
                        path,
                        code: "cas_non_regular_entry",
                        message: "CAS entry is not a regular file".into(),
                    });
                    continue;
                }
                let object_id = match object_id_from_path(&self.objects_dir, &path) {
                    Ok(id) => id,
                    Err(error) => {
                        report.issues.push(CasScrubIssue {
                            path,
                            code: error.code(),
                            message: error.to_string(),
                        });
                        continue;
                    }
                };
                // This file itself: a sound copy elsewhere must not hide it.
                if let Err(error) = self.verify_loose(&object_id) {
                    report.issues.push(CasScrubIssue {
                        path,
                        code: error.code(),
                        message: error.to_string(),
                    });
                }
            }
        }
        let catalog = self.catalog()?;
        if catalog.is_fresh() {
            // An audit view: its catalog was read from the database now.
            self.scrub_registered(catalog, &mut report);
        } else {
            self.scrub_registered(&self.reread_catalog()?, &mut report);
        }
        report
            .issues
            .sort_by(|left, right| left.path.cmp(&right.path));
        Ok(report)
    }

    /// The registered catalog, read from the database now: an inline pack's
    /// image is reread, as a pack file is, never the one this view loaded.
    /// The root must still be this view's and the database this Store's; the
    /// root and its metadata directory stay pinned and are checked at their
    /// paths again once the catalog is read.
    fn reread_catalog(&self) -> CasResult<RegisteredCatalog> {
        let root = self.pinned_root()?;
        let metadata = root
            .open_child_for_traversal(OsStr::new(super::super::layout::METADATA_DIR_NAME))
            .map_err(|error| io_error("pin Store metadata", &self.root, error))?;
        let path = self
            .root
            .join(super::super::layout::METADATA_DIR_NAME)
            .join(super::super::layout::SQLITE_FILE_NAME);
        let database = |error: super::super::sqlite::ScmSchemaError| {
            io_error(
                "open Store database",
                &path,
                io::Error::other(error.to_string()),
            )
        };
        let connection =
            super::super::sqlite::open_read_only(&path, std::time::Duration::from_secs(5))
                .map_err(database)?;
        super::super::sqlite::validate_store_identity(&connection, &self.store_id)
            .map_err(database)?;
        let catalog = RegisteredCatalog::load_fresh(&connection, self)?;
        for pinned in [&root, &metadata] {
            pinned
                .verify_path_identity()
                .map_err(|error| io_error("verify Store binding", &self.root, error))?;
        }
        Ok(catalog)
    }
}

impl NativeCas {
    /// Scrub of the registered packs (loose files are walked by `scrub`
    /// itself).
    pub(super) fn scrub_registered(
        &self,
        catalog: &RegisteredCatalog,
        report: &mut CasScrubReport,
    ) {
        catalog.audit_packs(self, |path, audited| {
            report.checked_objects += 1;
            if let Some((name, error)) = audited.failure() {
                report.issues.push(CasScrubIssue {
                    path: path.to_path_buf(),
                    code: error.code(),
                    message: format!("{name}{error}"),
                });
            }
        });
    }
}
