//! The files an operation moves between a checkout and a private directory, where
//! its new ones wait and those they replace stay.
use super::*;
use crate::secure_fs::{PinnedDirectory, PinnedFile};
use layrs_core::scm::FileId;

/// Below `.layrs`: where a hydration prepares its files.
pub(super) const STAGING: &str = "projection-staging";
/// Below `.layrs`: where the operations that replace files work.
pub(super) const QUARANTINE: &str = "projection-quarantine";

/// A file to move: at `path` in the checkout or under `name` in the private
/// directory, and still the very one that had this `identity`.
pub(super) struct Moved<'a> {
    pub path: &'a str,
    pub name: String,
    pub file: CapturedFile,
    pub identity: &'a str,
}

pub(super) struct Exchange<'a> {
    held: &'a format::Held,
    pub checkout: PinnedDirectory,
    pub directory: PinnedDirectory,
    directory_path: PathBuf,
}
impl<'a> Exchange<'a> {
    fn new(
        held: &'a format::Held,
        area: &str,
        name: &str,
        directory: impl FnOnce(&PinnedDirectory) -> io::Result<PinnedDirectory>,
    ) -> Result<Self> {
        let root = &held.store.root;
        let checkout = PinnedDirectory::open(root)?;
        Ok(Self {
            held,
            directory: directory(&checkout.open_child(".layrs".as_ref())?)?,
            checkout,
            directory_path: root.join(".layrs").join(area).join(name),
        })
    }

    /// Makes the private directory `name` of an operation that starts.
    pub fn create(held: &'a format::Held, area: &str, name: &str) -> Result<Self> {
        Self::new(held, area, name, |control| {
            let area = if area == QUARANTINE {
                control.ensure_private_child(area.as_ref())
            } else {
                control.ensure_child(area.as_ref())
            };
            area?.ensure_private_child(name.as_ref())
        })
    }

    /// Opens the directory `name` that a journal names, with its identity if the
    /// journal has it.
    pub fn open(
        held: &'a format::Held,
        area: &str,
        name: &str,
        identity: Option<&str>,
    ) -> Result<Self> {
        let exchange = Self::new(held, area, name, |control| {
            let area = control.open_child(area.as_ref())?;
            match identity {
                Some(_) => area.open_private_child_for_write(name.as_ref()),
                None => area.open_child(name.as_ref()),
            }
        })?;
        if identity.is_some_and(|identity| identity != exchange.directory.identity_token()) {
            return Err(invalid(
                "the private directory of the operation was replaced",
            ));
        }
        Ok(exchange)
    }

    /// Writes a new file under `name`: the content `file_id`, of at most `limit`
    /// bytes. Returns it with its identity.
    pub fn stage(
        &self,
        name: &str,
        (file_id, executable): (&FileId, bool),
        limit: u64,
        write: impl FnOnce(&mut dyn io::Write) -> Result<()>,
    ) -> Result<(CapturedFile, String)> {
        let mut staged = self.directory.create_file(name.as_ref())?;
        let mut writer = install::files::FileWriter::new(staged.file_mut(), limit);
        write(&mut writer)?;
        let file = CapturedFile {
            bytes: writer.finish(file_id)?,
            file_id: file_id.clone(),
            executable,
        };
        install::files::set_mode(staged.file(), executable)?;
        staged.file().sync_all()?;
        Ok((file, file::identity(staged.file())?))
    }

    /// Whether the file is in the private directory.
    pub fn holds(&self, moved: &Moved) -> Result<bool> {
        file::present(&self.directory_path.join(&moved.name))
    }

    pub fn aside(&self, moved: &Moved) -> Result<PinnedFile> {
        file::verified(&self.directory, &moved.name, &moved.file, moved.identity)
    }

    pub fn installed(&self, moved: &Moved) -> Result<PinnedFile> {
        file::verified(&self.checkout, moved.path, &moved.file, moved.identity)
    }

    /// The file is intact, on one side or the other.
    pub fn verify(&self, moved: &Moved) -> Result<()> {
        if self.holds(moved)? {
            self.aside(moved)?;
        } else {
            self.installed(moved)?;
        }
        Ok(())
    }

    pub fn require_absent(&self, path: &str) -> Result<()> {
        install::files::destination_absent(&self.checkout, &self.held.store.root, path)
    }

    /// Moves a file out of the checkout, unless that is done.
    pub fn set_aside(&self, moved: &Moved) -> Result<()> {
        if !self.holds(moved)? {
            let pin = self.installed(moved)?;
            if pin.rename_to(&self.directory, moved.name.as_ref())? {
                return Err(invalid("quarantine collision; nothing overwritten"));
            }
            pin.sync_parent()?;
            self.directory.sync()?;
        }
        self.aside(moved)?;
        self.settle()
    }

    /// Moves a new file to its path, where nothing may be, unless that is done.
    pub fn install(&self, moved: &Moved) -> Result<()> {
        if self.holds(moved)? {
            self.require_absent(moved.path)?;
            let pin = self.aside(moved)?;
            let (parent, name) = self.checkout.components_to_parent(Path::new(moved.path))?;
            if pin.rename_to(&parent, &name)? {
                return Err(invalid("destination appeared; nothing overwritten"));
            }
            parent.sync()?;
            self.directory.sync()?;
        }
        self.installed(moved)?;
        self.settle()
    }

    fn settle(&self) -> Result<()> {
        self.checkout.verify_path_identity()?;
        self.held.verify()
    }
}
