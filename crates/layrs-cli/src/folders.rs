//! The working folders of a Store, found from the one a command runs in.
use crate::{
    error::{CliError, error, not_found},
    render::quoted,
};
use layrs_client_core::native_scm::{
    NativeClientError, NativeWorkspace, RoomKind, RoomRecord, WorkspaceState, is_folder_gone,
    room_on, virtual_room_origin,
};
use layrs_core::scm::{LayerId, StepId};
use layrs_store_local::scm_v1::NativeStoreOpen;
use std::path::{Path, PathBuf};

/// The folders made for a command, the deepest first, taken away again if the
/// command leaves them empty.
pub(crate) struct NewFolder(Vec<PathBuf>);

impl NewFolder {
    pub fn make(path: &Path) -> Result<Self, CliError> {
        let missing = path.ancestors().take_while(|folder| !folder.exists());
        let made = Self(missing.map(Path::to_owned).collect());
        std::fs::create_dir_all(path).map_err(|e| {
            CliError::usage(format!("cannot make the folder {}: {e}", path.display()))
        })?;
        Ok(made)
    }
}

impl Drop for NewFolder {
    fn drop(&mut self) {
        let mut made = self.0.iter().filter(|folder| folder.exists());
        made.all(|folder| std::fs::remove_dir(folder).is_ok());
    }
}

/// A working folder, with the state that opening it read. It reads on in the
/// session that opened it, for which every writer of the Store waits: to be
/// released before another folder writes, or a lock is waited for.
pub(crate) struct Folder {
    pub workspace: NativeWorkspace,
    pub state: WorkspaceState,
}

impl Folder {
    fn new(
        (workspace, session, state): (NativeWorkspace, NativeStoreOpen, WorkspaceState),
    ) -> Self {
        workspace.adopt_session(session);
        Self { workspace, state }
    }

    fn discover(root: &Path) -> Result<Self, CliError> {
        let found = NativeWorkspace::discover_session(root);
        found.map(Self::new).map_err(not_found)
    }

    pub fn root(&self) -> &Path {
        Path::new(self.state.worktree.checkout_root())
    }

    /// The Layer its files follow.
    pub fn active_layer(&self) -> Option<&LayerId> {
        let own = self.state.own_worktree();
        own.and_then(|own| own.active_layer_id())
    }

    /// The heads of `layer`, as this folder sees it.
    pub fn heads(&self, layer: &LayerId) -> &[StepId] {
        self.state.view.heads_of(layer)
    }

    fn sees(&self, layer: &LayerId) -> bool {
        self.state.layers.iter().any(|seen| seen.id() == layer)
    }
}

/// Where a command runs.
pub(crate) struct Here {
    /// The folder; for a virtual Room, whose files only its host writes, the
    /// one of its project.
    pub folder: Folder,
    /// The Room that the folder is.
    pub room: Option<RoomRecord>,
    in_virtual_room: bool,
    pub rooms: Vec<RoomRecord>,
}

impl Here {
    pub fn find(start: &Path) -> Result<Self, CliError> {
        let virtual_room = virtual_room_origin(start).map_err(error)?;
        let folder = Folder::discover(virtual_room.as_ref().map_or(start, |(_, project)| project))?;
        let rooms = folder.workspace.rooms().map_err(error)?;
        let root = virtual_room.as_ref().map(|(room, _)| room.as_path());
        let room = room_at(&rooms, root.unwrap_or(folder.root())).cloned();
        Ok(Self {
            in_virtual_room: virtual_room.is_some(),
            folder,
            room,
            rooms,
        })
    }

    /// This place, read again after a wait. Another project that took its path
    /// meanwhile is refused.
    pub fn again(&self, start: &Path) -> Result<Self, CliError> {
        let now = Self::find(start)?;
        if now.folder.workspace.worktree_id() != self.folder.workspace.worktree_id() {
            return Err(CliError::runtime(format!(
                "Another project took the place of {} while this command waited, and nothing was changed: see which one is there before you run it again",
                self.folder.root().display()
            )));
        }
        Ok(now)
    }

    /// The folder, for a command that makes or writes files there.
    pub fn writable(&self) -> Result<&Folder, CliError> {
        if self.in_virtual_room {
            return Err(CliError::usage(
                "This is a virtual Room, whose files only its host writes: run this in a physical folder",
            ));
        }
        Ok(&self.folder)
    }

    pub fn is(&self, room: &RoomRecord) -> bool {
        self.room.as_ref().is_some_and(|own| own.name == room.name)
    }

    /// The Layer that the work done here goes to.
    pub fn layer(&self) -> Option<LayerId> {
        match &self.room {
            Some(room) if self.in_virtual_room => Some(room.layer_id.clone()),
            _ => self.folder.active_layer().cloned(),
        }
    }

    /// The folder that owns the Store, unless it is this one.
    pub fn project(&self) -> Result<Option<Folder>, CliError> {
        let store = self.folder.workspace.store_root();
        let root = store.parent();
        let root = root.ok_or_else(|| CliError::runtime("Store has no project folder"))?;
        if same_path(root, self.folder.root()) {
            return Ok(None);
        }
        Folder::discover(root).map(Some)
    }

    /// The Layer named `name`, which may be that of a Room, by its own name too.
    pub fn layer_named(&self, name: &str) -> Result<LayerId, CliError> {
        let (layer, exact) = match name.strip_prefix("@layer:") {
            Some(layer) => (layer, true),
            None => (name, false),
        };
        let mut rooms = self.rooms.iter();
        let of_a_room =
            rooms.find(|room| room.layer_name == layer || room.layer_id.as_str() == layer);
        if let Some(room) = of_a_room {
            return Ok(room.layer_id.clone());
        }
        let mut rooms = self.rooms.iter().filter(|_| !exact);
        let room = rooms.find(|room| room.name == layer);
        let mut found = named_in(&self.folder.state, layer);
        if found.is_empty() {
            if let Some(project) = self.project()? {
                found = named_in(&project.state, layer);
            }
        }
        found.extend(room.map(|room| room.layer_id.clone()));
        match found.as_slice() {
            [layer] => Ok(layer.clone()),
            [] => Err(CliError::usage(format!(
                "No Room or Layer is named {layer}: see `layrs room list` and `layrs layers`"
            ))),
            _ => Err(CliError::usage(format!(
                "Several Rooms or Layers are named {layer}: say `@layer:{layer}`, the ID of a Layer (`layrs layers`), or the name of a Room's Layer (`layrs room list`)"
            ))),
        }
    }

    /// What names `layer` in a sentence, and in a command to copy.
    pub fn layer_label(&self, layer: &LayerId) -> String {
        if let Some(room) = room_on(&self.rooms, layer) {
            return room.layer_name.clone();
        }
        let made_since = !self.folder.sees(layer);
        let project = made_since.then(|| self.project().ok().flatten()).flatten();
        let folder = project.as_ref().unwrap_or(&self.folder);
        let label = folder.state.layer_label(layer);
        if self.rooms.iter().any(|room| room.name == label) {
            return quoted(&format!("@layer:{label}"));
        }
        quoted(label)
    }

    /// Where a merge into `layer` is written, unless it is here: the folder
    /// whose files follow it, or else the project, which sees every Layer that
    /// was not made in a Room.
    pub fn folder_of(&self, layer: &LayerId) -> Result<Option<Folder>, CliError> {
        if !self.in_virtual_room && self.folder.active_layer() == Some(layer) {
            return Ok(None);
        }
        let project = self.project()?;
        let owner = project.as_ref().unwrap_or(&self.folder);
        if owner.active_layer() != Some(layer) {
            let workspace = &self.folder.workspace;
            if let Some(worktree) = workspace.worktree_on(layer).map_err(error)? {
                let (id, root) = (worktree.id().as_str(), worktree.checkout_root());
                let mut rooms = self.rooms.iter();
                let room = rooms.find(|room| room.worktree_id.as_deref() == Some(id));
                let opened = match room {
                    Some(room) if room.kind == RoomKind::Virtual => {
                        return Err(CliError::usage(format!(
                            "Room {} is virtual, and only its host writes its files: nothing can be merged there yet",
                            room.name
                        )));
                    }
                    Some(room) => Some(workspace.open_room(room).map_err(in_room(room))?),
                    // Deleted by hand: the project answers for it.
                    None if is_folder_gone(Path::new(root), Some(id)) => None,
                    None => Some(workspace.open_registered(id, root).map_err(error)?),
                };
                if opened.is_some() {
                    return Ok(opened.map(Folder::new));
                }
            }
        }
        Ok(project.filter(|project| project.sees(layer) || !self.folder.sees(layer)))
    }
}

/// A failure in the folder of `room`, which it names: what it advises is to be
/// done there.
pub(crate) fn in_room(room: &RoomRecord) -> impl Fn(NativeClientError) -> CliError {
    move |e| error(format!("Room {}, in {}: {e}", room.name, room.path))
}

fn named_in(state: &WorkspaceState, name: &str) -> Vec<LayerId> {
    let layers = state.layers.iter();
    let named = layers.filter(|layer| layer.name() == name || layer.id().as_str() == name);
    named.map(|layer| layer.id().clone()).collect()
}

/// The Room whose folder is `root`.
pub(crate) fn room_at<'r>(rooms: &'r [RoomRecord], root: &Path) -> Option<&'r RoomRecord> {
    let mut rooms = rooms.iter();
    rooms.find(|room| same_path(Path::new(&room.path), root))
}

fn same_path(a: &Path, b: &Path) -> bool {
    let normalize = |p: &Path| {
        let text = p.to_string_lossy().trim_end_matches(['\\', '/']).to_owned();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    normalize(a) == normalize(b)
}
