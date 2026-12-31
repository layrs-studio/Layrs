//! Rooms (ADR 0025): lightweight working folders, one per task or agent.
//!
//! A Room is a Worktree with its own Layer, recorded in the Store's room
//! registry (`.layrs/rooms/<name>.json`). Its folder lives outside the project
//! tree by default so tools scanning the project never see Room copies.
use super::{
    worktree_operations::{check_ready, own_worktree},
    worktrees::ordinary_identity,
    NativeClient, NativeClientError, NativeWorkspace, Result, WorkspaceState,
};
use layrs_core::projection::{PathSemantics, ReservedPaths};
use layrs_core::scm::{
    LayerHeadSet, LayerId, RepositoryView, StepId, Worktree, WorktreeId, WorktreeStatus,
    WorktreeViewState,
};
use layrs_graph::scm::Ancestry;
use layrs_store::scm::ScmReader;
use layrs_store_local::scm_v1::{
    durable_file, materialize,
    worktrees::{read_locator, registered_worktrees},
    NativeScmReader, NativeStoreOpen,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// How a Room presents its folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomKind {
    /// VFS: files appear when read and are copied on first write.
    Virtual,
    /// A complete physical folder.
    Physical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoomRecord {
    pub name: String,
    pub kind: RoomKind,
    pub path: String,
    pub layer_id: LayerId,
    pub layer_name: String,
    pub source_layer_id: Option<LayerId>,
    /// The Step that it began on, or the last one that it holds of a parent
    /// dropped since.
    pub base_step_id: StepId,
    pub worktree_id: Option<String>,
    /// VFS host ticket (virtual Rooms), used by Room commands to reach the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<serde_json::Value>,
    pub created_at: String,
    /// Its Step last merged into another Layer, and that Layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_step_id: Option<StepId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_layer_id: Option<LayerId>,
}

impl RoomRecord {
    /// Whether the Room is no longer in its folder, deleted or moved by hand.
    /// Something else may stand there: another project or Room, or a copy of
    /// this one, which is not the folder that the Store knows.
    pub fn is_gone(&self) -> bool {
        let id = self.worktree_id.as_deref();
        let id = id.filter(|_| self.kind == RoomKind::Physical);
        is_folder_gone(Path::new(&self.path), id)
    }

    /// Whether it was made from `parent`.
    pub fn is_from(&self, parent: &RoomRecord) -> bool {
        self.source_layer_id.as_ref() == Some(&parent.layer_id)
    }

    /// Whether it merges into `other`: made from it, or merged there last.
    pub fn goes_to(&self, other: &RoomRecord) -> bool {
        self.is_from(other) || self.merged_layer_id.as_ref() == Some(&other.layer_id)
    }

    /// Its Step last merged, if that was into `layer`.
    pub fn merged_into(&self, layer: &LayerId) -> Option<&StepId> {
        let there = self.merged_layer_id.as_ref() == Some(layer);
        self.merged_step_id.as_ref().filter(|_| there)
    }
}

/// The Room that works on `layer`.
pub fn room_on<'r>(rooms: &'r [RoomRecord], layer: &LayerId) -> Option<&'r RoomRecord> {
    rooms.iter().find(|room| room.layer_id == *layer)
}

/// Refuses `layer` to any other folder than that of the Room which works on it.
pub(super) fn check_no_room_on(rooms: &[RoomRecord], layer: &LayerId) -> Result<()> {
    let Some(room) = room_on(rooms, layer).filter(|room| !room.is_gone()) else {
        return Ok(());
    };
    let (name, layer, path) = (&room.name, &room.layer_name, &room.path);
    Err(NativeClientError::Refused(format!(
        "Layer {layer} is that of Room {name}: work on it there, in {path}, or bring its work here with `layrs merge {layer}`"
    )))
}

/// Whether the folder at `root` is not there any more: no folder of a Store,
/// or not the one of the Worktree `id`, if it is given.
pub fn is_folder_gone(root: &Path, id: Option<&str>) -> bool {
    use std::io::ErrorKind::{InvalidData, NotADirectory, NotFound};
    match (std::fs::symlink_metadata(root.join(".layrs")), id) {
        (Ok(store), _) if store.is_dir() => true,
        (Ok(_), None) => false,
        (Ok(_), Some(id)) => match read_locator(root) {
            Ok(found) => found.worktree_id.as_str() != id,
            Err(e) => matches!(e.kind(), InvalidData | NotFound | NotADirectory),
        },
        (Err(e), _) => matches!(e.kind(), NotFound | NotADirectory),
    }
}

/// Whether the files of `worktree`, which sees `view`, follow `layer`.
fn follows(worktree: &Worktree, view: &RepositoryView, layer: &LayerId) -> bool {
    let state = view.worktree(worktree.id());
    state.and_then(WorktreeViewState::active_layer_id) == Some(layer)
}

/// `steps`, without any that another one holds.
fn last_of(store: &NativeStoreOpen, steps: &BTreeSet<StepId>) -> Result<Vec<StepId>> {
    let reader = NativeScmReader::new(store)?;
    let mut last = Vec::new();
    for step in steps {
        if !reader.is_held(step, steps.iter().filter(|other| *other != step))? {
            last.push(step.clone());
        }
    }
    Ok(last)
}

/// Not to be asked of the project, whose `.layrs` is the Store.
fn is_gone(worktree: &Worktree) -> bool {
    let root = Path::new(worktree.checkout_root());
    is_folder_gone(root, Some(worktree.id().as_str()))
}

/// Paths that a Room's folder holds and its last Step does not.
#[derive(Debug, Default)]
pub struct LostWithFolder {
    /// Edited or made since the capture. A path gone since loses nothing.
    pub changed: Vec<String>,
    /// What the capture leaves out (`.layrsignore`, `.git`), each non-empty
    /// folder named once.
    pub left_out: Vec<String>,
}

fn base_step_of(worktree: &WorktreeViewState) -> Result<StepId> {
    let step = worktree.base_step_id().cloned();
    step.ok_or(NativeClientError::Missing("base Step"))
}

fn is_empty_folder(path: &Path) -> std::io::Result<bool> {
    // Never the folder a link leads to.
    Ok(std::fs::symlink_metadata(path)?.is_dir() && std::fs::read_dir(path)?.next().is_none())
}

/// 1-64 characters of `[A-Za-z0-9._-]`, not starting with `.` or `-`: safe as
/// a file name on every platform and inside a Layer name.
fn validate_room_name(name: &str) -> Result<()> {
    let portable = ReservedPaths::new([], PathSemantics::PortableWindows)
        .and_then(|reserved| reserved.check_path(name))
        .is_ok();
    let valid = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !name.starts_with(['.', '-'])
        && portable;
    if valid {
        Ok(())
    } else {
        Err(NativeClientError::InvalidState(
            "Room names use 1-64 letters, digits, '.', '_' or '-', do not start with '.' or '-' nor end with '.', and are no name Windows reserves (con, nul, com1...)",
        ))
    }
}

/// The Layer name a Room works on.
pub fn room_layer_name(name: &str) -> String {
    format!("room/{name}")
}

/// Built-in parent of all Room folders for a Space, outside any project tree
/// (`NativeWorkspace::rooms_location` applies the project's or the user's
/// choice first):
/// Windows `%LOCALAPPDATA%\Layrs\rooms\<space>`, Linux
/// `$XDG_DATA_HOME/layrs/rooms/<space>`. A Room must share its Store's volume
/// (journaled materialization renames), so when that user directory is on
/// another volume the Rooms go next to the project instead:
/// `<project parent>/<project>.rooms/`.
pub fn default_rooms_parent(
    project_root: &Path,
    space_name: &str,
    space_id: &str,
) -> Result<PathBuf> {
    let base = default_rooms_base()?;
    if !same_volume_prefix(&base, project_root) {
        let name = project_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".into());
        let parent = project_root
            .parent()
            .ok_or(NativeClientError::InvalidState(
                "project folder has no parent",
            ))?;
        return Ok(parent.join(format!("{name}.rooms")));
    }
    Ok(base.join(space_folder_name(space_name, space_id)))
}

/// A Space's folder name under a shared Rooms parent: a readable slug of its
/// name and a short hash of its id, stable and distinct per Space.
pub(super) fn space_folder_name(space_name: &str, space_id: &str) -> String {
    let slug: String = space_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug.chars().take(32).collect();
    let short = blake3::hash(space_id.as_bytes()).to_hex()[..8].to_owned();
    if slug.is_empty() {
        short
    } else {
        format!("{slug}-{short}")
    }
}

/// Same drive (Windows) or same mount guess (Unix: always true; the Store
/// creation check is authoritative and reports any mismatch).
fn same_volume_prefix(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Component;
        let prefix = |p: &Path| match p.components().next() {
            Some(Component::Prefix(prefix)) => {
                Some(prefix.as_os_str().to_string_lossy().to_ascii_lowercase())
            }
            _ => None,
        };
        prefix(a).is_some() && prefix(a) == prefix(b)
    }
    #[cfg(not(windows))]
    {
        let _ = (a, b);
        true
    }
}

fn default_rooms_base() -> Result<PathBuf> {
    let missing = || NativeClientError::Missing("user data directory for Rooms");
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|base| PathBuf::from(base).join("Layrs").join("rooms"))
            .ok_or_else(missing)
    }
    #[cfg(unix)]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".local").join("share"))
            })
            .map(|base| base.join("layrs").join("rooms"))
            .ok_or_else(missing)
    }
}

impl NativeWorkspace {
    /// `.layrs/rooms` of the Store this Worktree belongs to.
    pub fn rooms_registry(&self) -> PathBuf {
        self.store_root().join("rooms")
    }

    pub fn rooms(&self) -> Result<Vec<RoomRecord>> {
        let directory = self.rooms_registry();
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut rooms = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match read_record(&path) {
                Ok(room) => rooms.push(room),
                // Dropped by another command since the folder was read.
                Err(NativeClientError::Missing(_)) => {}
                Err(error) => return Err(error),
            }
        }
        rooms.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(rooms)
    }

    /// Opens a physical Room's folder for a command that reads, captures or
    /// deletes it: exactly its recorded path (no search upwards), holding the
    /// Room's own Worktree of this Store. Returns it with the session that
    /// opened it (`NativeWorkspace::open_session`) and its state, whose
    /// folder identity binds any later step (a rename, a purge) to this very
    /// folder. Anything else found there refuses: a Room moved
    /// away and another project created at its path may share its Steps,
    /// never its Store and Worktree.
    pub fn open_room(
        &self,
        room: &RoomRecord,
    ) -> Result<(NativeWorkspace, NativeStoreOpen, WorkspaceState)> {
        if room.is_gone() {
            return Err(NativeClientError::Refused(format!(
                "its folder was moved, replaced or deleted: put it back, or let the Room go with `layrs room drop {} --force`",
                room.name
            )));
        }
        let id = room.worktree_id.as_deref();
        let id = id.ok_or(NativeClientError::Missing("Worktree of the Room"))?;
        self.open_registered(id, &room.path)
    }

    /// Opens the folder at `root`, only while it holds the Worktree `id` of this
    /// Store.
    pub fn open_registered(
        &self,
        id: &str,
        root: &str,
    ) -> Result<(NativeWorkspace, NativeStoreOpen, WorkspaceState)> {
        let (workspace, session, state) = NativeWorkspace::open_session(root)?;
        if id != workspace.worktree_id().as_str()
            || workspace.store_identity() != self.store_identity()
            || workspace.metadata_identity() != self.metadata_identity()
        {
            return Err(NativeClientError::InvalidState(
                "the folder holds another Worktree or project (moved or replaced?): nothing was changed",
            ));
        }
        Ok((workspace, session, state))
    }

    /// The Worktree whose files follow `layer`.
    pub fn worktree_on(&self, layer: &LayerId) -> Result<Option<Worktree>> {
        let following = Self::following(&*self.session_store()?, layer)?;
        Ok(following.into_iter().next().map(|(worktree, _)| worktree))
    }

    /// The Worktrees whose files follow `layer`, with what each sees: first those
    /// whose folder is there.
    fn following(
        store: &NativeStoreOpen,
        layer: &LayerId,
    ) -> Result<Vec<(Worktree, RepositoryView)>> {
        let mut following = Self::views(store)?;
        following.retain(|(worktree, view)| follows(worktree, view, layer));
        following.sort_by_key(|(worktree, _)| is_gone(worktree));
        Ok(following)
    }

    /// The heads of `layer` in the folders whose files follow it, without any that
    /// another one holds, or, if no such folder is there, `latest_heads`.
    pub(super) fn heads_elsewhere(
        &self,
        store: &NativeStoreOpen,
        layer: &LayerId,
    ) -> Result<Vec<StepId>> {
        let project = self.project_identity()?;
        let mut heads = BTreeSet::new();
        for (worktree, view) in Self::views(store)? {
            let is_there = || project == worktree.filesystem_identity() || !is_gone(&worktree);
            if follows(&worktree, &view, layer) && is_there() {
                heads.extend(view.heads_of(layer).iter().cloned());
            }
        }
        if heads.is_empty() {
            return self.latest_heads(layer);
        }
        last_of(store, &heads)
    }

    /// What names the one Layer, but for `layer`, whose last Step is `step` as a folder
    /// sees it: this one may not know a Room made since. None when several are there:
    /// nothing tells which one made it.
    pub(super) fn other_layer_at(&self, step: &StepId, layer: &LayerId) -> Result<Option<String>> {
        let store = self.session_store()?;
        let views = Self::views(&store)?;
        let heads = views.iter().flat_map(|(_, view)| view.layer_heads());
        let there = heads.filter(|heads| heads.step_ids().contains(step));
        let there: BTreeSet<_> = there.map(LayerHeadSet::layer_id).collect();
        let mut there = there.into_iter().filter(|other| *other != layer);
        let Some(other) = there.next().filter(|_| there.next().is_none()) else {
            return Ok(None);
        };
        let mut state = self.state_with(&store)?;
        if state.view.heads_of(other).is_empty() {
            let made_since = NativeScmReader::new(&store)?.get_layer(other)?;
            state.layers.extend(made_since);
        }
        Ok(Some(state.layer_label(other).to_owned()))
    }

    /// The identity of the project's own folder, which holds the Store.
    fn project_identity(&self) -> Result<String> {
        let project = self.store_root().parent();
        let project = project.ok_or(NativeClientError::Missing("folder of the project"))?;
        Ok(ordinary_identity(project)?)
    }

    /// The Worktrees, with what each sees.
    fn views(store: &NativeStoreOpen) -> Result<Vec<(Worktree, RepositoryView)>> {
        let mut views = Vec::new();
        for worktree in registered_worktrees(store)? {
            let view = NativeClient::view_of_worktree(store, worktree.id())?;
            views.push((worktree, view));
        }
        Ok(views)
    }

    /// The heads of `layer` that this folder sees (it may have received later
    /// ones), those of the folders whose files follow it, and those of the project,
    /// where the merges into a Layer that no folder follows are recorded, without
    /// any that another one holds.
    pub fn latest_heads(&self, layer: &LayerId) -> Result<Vec<StepId>> {
        let store = self.session_store()?;
        let state = self.state_with(&store)?;
        let project = self.project_identity()?;
        let mut heads: BTreeSet<_> = state.view.heads_of(layer).iter().cloned().collect();
        for (worktree, view) in Self::views(&store)? {
            let is_project = project == worktree.filesystem_identity();
            if is_project || follows(&worktree, &view, layer) {
                heads.extend(view.heads_of(layer).iter().cloned());
            }
        }
        last_of(&store, &heads)
    }

    /// Whether `layer` holds `step` for good, as one of the folders whose files
    /// follow it sees it. When there is none, those that were deleted by hand
    /// answer, and this one.
    pub fn keeps(&self, layer: &LayerId, step: &StepId) -> Result<bool> {
        let store = self.session_store()?;
        let state = self.state_with(&store)?;
        // This folder first: a project may have many others to read.
        let is_own = own_worktree(&state)?.active_layer_id() == Some(layer);
        if is_own && self.stays(&state.view, self.worktree_id(), layer, step)? {
            return Ok(true);
        }
        let following = Self::following(&store, layer)?;
        let is_followed = is_own || following.iter().any(|(worktree, _)| !is_gone(worktree));
        for (worktree, view) in &following {
            let answers = is_gone(worktree) != is_followed;
            if answers && self.stays(view, worktree.id(), layer, step)? {
                return Ok(true);
            }
        }
        if is_followed {
            return Ok(false);
        }
        let heads = state.view.heads_of(layer);
        Ok(self.is_held(step, heads)? && self.conflicts_at(heads)?.is_empty())
    }

    /// Whether the folder of `worktree`, whose files follow `layer`, holds `step`
    /// in `view`. A merge that left conflicts to resolve may still be undone: only
    /// the Step that the files stay on counts.
    fn stays(
        &self,
        view: &RepositoryView,
        worktree: &WorktreeId,
        layer: &LayerId,
        step: &StepId,
    ) -> Result<bool> {
        let folder = view.worktree(worktree);
        let folder = folder.ok_or(NativeClientError::Missing("Worktree View state"))?;
        if folder.status() == WorktreeStatus::Conflicted {
            return self.is_held(step, &[base_step_of(folder)?]);
        }
        self.is_held(step, view.heads_of(layer))
    }

    /// Refuses to take this folder to the Layer `name` when a Room is on one side:
    /// the merges and the drop of a Room go by its own Layer (ADR 0025).
    pub(super) fn check_stays_on_layer(&self, name: &str) -> Result<()> {
        let rooms = self.rooms()?;
        if rooms.is_empty() {
            return Ok(());
        }
        let layer = self.layer_named(name)?;
        let id = Some(self.worktree_id().as_str());
        let own = rooms.iter().find(|room| room.worktree_id.as_deref() == id);
        match own {
            None => check_no_room_on(&rooms, &layer),
            Some(own) if own.layer_id == layer => Ok(()),
            Some(_) => Err(NativeClientError::Refused(
                "a Room stays on its own Layer: `layrs merge LAYER` brings the work of another one here, and `layrs room new` makes a Room for another task".into(),
            )),
        }
    }

    pub fn room(&self, name: &str) -> Result<RoomRecord> {
        validate_room_name(name)?;
        read_record(&self.rooms_registry().join(record_name(name)))
    }

    /// `room` as its record is now, refused if it is another Room of that name.
    pub fn room_again(&self, room: &RoomRecord) -> Result<RoomRecord> {
        same_room(&self.rooms_registry(), room)
    }

    /// Records a Room; refuses to replace an existing record of that name.
    pub fn record_room(&self, record: &RoomRecord) -> Result<()> {
        validate_room_name(&record.name)?;
        self.create_rooms_registry()?;
        match self.stage_record(record)?.create() {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(
                NativeClientError::InvalidState("a Room with this name already exists"),
            ),
            created => Ok(created?),
        }
    }

    /// Replaces the record of an existing Room (same name), only while it is
    /// still that Room (see `StagedRoomUpdate::commit`).
    pub fn update_room(&self, record: &RoomRecord) -> Result<()> {
        self.stage_room_update(record)?.commit()
    }

    /// Records the ticket of the new host of a virtual Room, alone: the drop of its
    /// parent may have changed the rest since `room` was read.
    pub fn record_room_ticket(
        &self,
        room: &mut RoomRecord,
        ticket: serde_json::Value,
    ) -> Result<()> {
        let directory = self.rooms_registry();
        let _lock = lock_registry(&directory)?;
        *room = same_room(&directory, room)?;
        room.ticket = Some(ticket);
        Ok(self.stage_record(room)?.replace()?)
    }

    /// `update_room` in two halves: the new record is written and synced
    /// beside the old one now (e.g. while the operation it records runs),
    /// and replaces it only on `commit`; dropped uncommitted, it is removed.
    pub fn stage_room_update(&self, record: &RoomRecord) -> Result<StagedRoomUpdate> {
        self.room(&record.name)?;
        Ok(StagedRoomUpdate {
            staged: self.stage_record(record)?,
            directory: self.rooms_registry(),
            room: record.clone(),
        })
    }

    /// The folder of the Room records, durable before anything is put there.
    pub(super) fn create_rooms_registry(&self) -> Result<PathBuf> {
        let directory = self.rooms_registry();
        layrs_store_local::create_dir_all_durable(&directory)?;
        Ok(directory)
    }

    fn stage_record(&self, record: &RoomRecord) -> Result<durable_file::Staged> {
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|_| NativeClientError::InvalidState("Room record encoding failed"))?;
        let name = record_name(&record.name);
        Ok(durable_file::Staged::write(
            &self.rooms_registry(),
            &name,
            &bytes,
        )?)
    }

    /// Retires a Room's Worktree: its history stays, but it is no longer
    /// listed, discovered or protected as a registered folder.
    pub fn retire_worktree(&self, id: &str) -> Result<()> {
        let id = WorktreeId::parse(id.to_owned())?;
        if &id == self.worktree_id() {
            return Err(NativeClientError::InvalidState(
                "cannot retire the current folder",
            ));
        }
        layrs_store_local::scm_v1::worktrees::retire_worktree(
            self.store_root(),
            self.store_identity(),
            self.metadata_identity(),
            &id,
        )?;
        Ok(())
    }

    /// What deleting `room`'s folder, set aside at `root` since its capture as
    /// `step`, would lose. Read as before any deletion: a file whose stamp the
    /// capture recorded is not opened.
    pub fn lost_with_folder(
        &self,
        room: &RoomRecord,
        root: &Path,
        identity: &str,
        step: &layrs_core::scm::StepId,
    ) -> Result<LostWithFolder> {
        use layrs_store_local::scm_v1::{change_index::ChangeIndex, checkout};
        let kept = self.read_step_projection(step)?;
        let worktree = room.worktree_id.clone();
        let worktree = worktree.map(WorktreeId::parse).transpose()?;
        let mut index = worktree.and_then(|id| ChangeIndex::load(self.store_root(), &id));
        if let Some(index) = &mut index {
            index.resolve(&kept);
        }
        let tracked = checkout::SortedPaths::new(&kept)
            .ok_or(NativeClientError::InvalidState("unsorted Step projection"))?;
        let found = checkout::CheckoutReader::open(root, Some(identity))?.observe(
            &tracked,
            Some(&kept),
            Some(&|path, listed| super::filesystem::trusted_file(index.as_ref()?, path, listed)),
            checkout::Passes::Equal,
        )?;
        let mut lost = LostWithFolder::default();
        if found.entries != kept {
            let kept: std::collections::HashMap<_, _> = kept
                .iter()
                .map(|entry| (entry.path.as_str(), &entry.content))
                .collect();
            let changed = found.entries.into_iter();
            lost.changed = changed
                .filter(|entry| kept.get(entry.path.as_str()) != Some(&&entry.content))
                .map(|entry| entry.path)
                .collect();
        }
        for path in found.left_out {
            // Only the exact marker of this folder: on a case-sensitive
            // volume, a `.LAYRS` beside it is an ordinary entry.
            if path != ".layrs" && !is_empty_folder(&root.join(&path))? {
                lost.left_out.push(path);
            }
        }
        lost.left_out.sort();
        Ok(lost)
    }

    /// The last Step of the Worktree `id`, which may be retired, not ready, or
    /// without its folder.
    pub fn last_step(&self, id: &WorktreeId) -> Result<StepId> {
        let store = self.session_store()?;
        base_step_of(&NativeClient::worktree_state_with(&store, id)?)
    }

    /// The heads of `layer` that the Worktree `id` sees, whatever became of it.
    pub fn heads_seen_by(&self, id: &WorktreeId, layer: &LayerId) -> Result<Vec<StepId>> {
        let view = NativeClient::view_of_worktree(&*self.session_store()?, id)?;
        Ok(view.heads_of(layer).to_vec())
    }

    /// Whether `step` is one of `heads`, or an ancestor of one.
    pub fn is_held(&self, step: &StepId, heads: &[StepId]) -> Result<bool> {
        let store = self.session_store()?;
        Ok(NativeScmReader::new(&store)?.is_held(step, heads)?)
    }

    /// The last Steps that `a` and `b` have in common.
    pub fn shared_steps(&self, a: &StepId, b: &StepId) -> Result<Vec<StepId>> {
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?;
        let parents = |id: &StepId| -> Result<Vec<StepId>> {
            let step = reader.get_step(id)?;
            let step = step.ok_or(NativeClientError::Missing("Step"))?;
            Ok(step.parent_step_ids().to_vec())
        };
        Ancestry::read(&[a.clone(), b.clone()], parents)?.merge_bases(parents)
    }

    /// The last Step of `room`, captured or materialized, on its Worktree `id`: a
    /// merge takes it without capturing the Room, as git merges a branch's last
    /// commit. A pending recovery, a Worktree that is not ready, or a Room that an
    /// older version moved off its own Layer, refuses.
    pub fn room_step(&self, room: &RoomRecord, id: &WorktreeId) -> Result<StepId> {
        while materialize::recovery_pending(&*self.session_store()?, id)? {
            if self.is_interrupted(id)? {
                return Err(NativeClientError::NeedsRepair);
            }
        }
        let store = self.session_store()?;
        let state = NativeClient::worktree_state_with(&store, id)?;
        check_ready(&state)?;
        if state.active_layer_id() != Some(&room.layer_id) {
            return Err(NativeClientError::Refused(format!(
                "the Room is not on its own Layer: `layrs layer use {}` takes it back, then `layrs merge LAYER` brings the work done on the other one",
                room.layer_name
            )));
        }
        base_step_of(&state)
    }

    /// Whether the Worktree `id` was retired (its Room dropped).
    pub fn worktree_retired(&self, id: &str) -> Result<bool> {
        let store = self.open_store()?;
        Ok(
            layrs_store_local::scm_v1::worktrees::retired_worktrees(store.layout().metadata_dir())?
                .contains(id),
        )
    }

    /// The filesystem identity of the folder of Worktree `id`, retired or
    /// not.
    pub fn worktree_identity(&self, id: &str) -> Result<Option<String>> {
        let id = WorktreeId::parse(id.to_owned())?;
        let store = self.open_store()?;
        Ok(NativeScmReader::new(&store)?
            .get_worktree(&id)?
            .map(|worktree| worktree.filesystem_identity().to_owned()))
    }

    /// Held by a whole `room new` or `room drop` (and its recovery) of the
    /// Room `name`: two of them never interleave. The caller reads the record
    /// once it holds the lock.
    pub fn lock_room(&self, name: &str) -> Result<std::fs::File> {
        validate_room_name(name)?;
        let directory = self.create_rooms_registry()?;
        lock_file(&directory.join(format!(".{name}.lock")))
    }

    /// Held while a Room is made from the Room `name`, which no drop takes away
    /// meanwhile.
    pub fn lock_parent_room(&self, name: &str) -> Result<std::fs::File> {
        let file = open_lock(&self.rooms_registry().join(format!(".{name}.lock")))?;
        fs2::FileExt::lock_shared(&file)?;
        self.room(name)?;
        Ok(file)
    }

    /// Held by a whole merge: two of them never write one folder at once. An undo
    /// and the drop of a Room hold it too. The held session is released before a
    /// wait, or the other merge could not write. Answers whether it waited: what
    /// was read before is then old.
    pub fn lock_merges(&self) -> Result<(std::fs::File, bool)> {
        let file = open_lock(&self.create_rooms_registry()?.join("merge.lock"))?;
        let waits = fs2::FileExt::try_lock_exclusive(&file).is_err();
        if waits {
            self.release_session();
            fs2::FileExt::lock_exclusive(&file)?;
        }
        Ok((file, waits))
    }

    /// Deletes a retired Room Worktree's change index (a cache).
    pub fn forget_change_index(&self, id: &str) -> Result<()> {
        let id = WorktreeId::parse(id.to_owned())?;
        layrs_store_local::scm_v1::change_index::ChangeIndex::remove(self.store_root(), &id);
        Ok(())
    }

    /// Removes a retired Room Worktree's staged attempt folders that no
    /// journal names (a materialization stopped while staging). Best effort.
    pub fn forget_staged_attempts(&self, id: &str) -> Result<()> {
        let id = WorktreeId::parse(id.to_owned())?;
        let _ = layrs_store_local::scm_v1::materialize::sweep_retired_attempts(
            &layrs_store_local::scm_v1::materialize::CheckoutTarget {
                worktree_id: &id,
                ..self.checkout_target()
            },
        );
        Ok(())
    }

    /// Removes the VFS journal of a retired virtual Room's Worktree (its
    /// records, lease and control staging), once its host stopped, through
    /// the pinned Store directories. Best effort: a leftover journal only
    /// takes space.
    pub fn forget_vfs_journal(&self, id: &str) -> Result<()> {
        let id = WorktreeId::parse(id.to_owned())?;
        let _ = layrs_store_local::scm_v1::vfs_recovery::remove_journal(
            self.store_root(),
            self.store_identity(),
            self.metadata_identity(),
            &id,
        );
        Ok(())
    }

    /// Removes the record of `room`, only while it is still that Room (not
    /// a later one of the same name).
    pub fn forget_room(&self, room: &RoomRecord) -> Result<()> {
        validate_room_name(&room.name)?;
        let directory = self.rooms_registry();
        let _lock = lock_registry(&directory)?;
        same_room(&directory, room)?;
        Ok(durable_file::remove(&directory, &record_name(&room.name))?)
    }
}

fn record_name(room: &str) -> String {
    format!("{room}.json")
}

/// Held by every replacement or removal of a Room record, so that checking
/// which Room a record is and writing it are one step: a delayed update
/// never resurrects a dropped Room or replaces a later one of the same name.
/// A creation needs no lock: it never replaces a record.
fn lock_registry(directory: &Path) -> Result<std::fs::File> {
    lock_file(&directory.join(".lock"))
}

fn lock_file(path: &Path) -> Result<std::fs::File> {
    let file = open_lock(path)?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// The record of `room` in this registry. Refuses unless it is that Room: the same
/// name, Worktree, Layer and creation time (its other fields may have changed).
fn same_room(registry: &Path, room: &RoomRecord) -> Result<RoomRecord> {
    let current = read_record(&registry.join(record_name(&room.name)))?;
    if current.name != room.name
        || current.worktree_id != room.worktree_id
        || current.layer_id != room.layer_id
        || current.created_at != room.created_at
    {
        return Err(NativeClientError::Refused(format!(
            "Room {} was dropped meanwhile, and another one has its name: see it with `layrs room list` before you run this command again",
            room.name
        )));
    }
    Ok(current)
}

/// Whether `root` still holds a virtual Room's control file.
pub fn is_virtual_room_root(root: &Path) -> bool {
    #[cfg(windows)]
    {
        layrs_vfs::read_control_file(root).is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        false
    }
}

/// Unregisters a virtual Room's disconnected VFS root so its folder can be
/// deleted (its work is already captured in the Store).
pub fn unregister_virtual_room(root: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        layrs_vfs::unregister_root(root)
            .map_err(|_| NativeClientError::InvalidState("VFS root could not be unregistered"))
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        Err(NativeClientError::InvalidState(
            "virtual Rooms need Windows",
        ))
    }
}

/// When `start` is inside a virtual Room: that Room's folder and the folder of
/// the project whose Store it uses (where the Room registry lives).
pub fn virtual_room_origin(start: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    #[cfg(windows)]
    {
        let start = std::path::absolute(start)?;
        for root in start.ancestors() {
            match std::fs::symlink_metadata(root.join(".layrs")) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    return Ok(None);
                }
                Ok(_) => {
                    let Ok((bytes, _)) = layrs_vfs::read_control_file(root) else {
                        return Ok(None);
                    };
                    let Ok(locator) = super::VfsWorktreeLocator::decode(&bytes) else {
                        return Ok(None);
                    };
                    let project = locator
                        .source
                        .store_root
                        .parent()
                        .ok_or(NativeClientError::InvalidState(
                            "Store has no project folder",
                        ))?
                        .to_path_buf();
                    return Ok(Some((root.to_path_buf(), project)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(None)
    }
    #[cfg(not(windows))]
    {
        let _ = start;
        Ok(None)
    }
}

fn read_record(path: &Path) -> Result<RoomRecord> {
    let bytes = std::fs::read(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => NativeClientError::Missing("Room"),
        _ => error.into(),
    })?;
    if bytes.len() > 256 * 1024 {
        return Err(NativeClientError::InvalidState("Room record is too large"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| NativeClientError::InvalidState("Room record is invalid"))
}

/// A Room record written and synced beside the one it replaces
/// (`NativeWorkspace::stage_room_update`).
pub struct StagedRoomUpdate {
    staged: durable_file::Staged,
    directory: PathBuf,
    room: RoomRecord,
}

impl StagedRoomUpdate {
    /// Replaces the Room's record with the staged one, only while it is
    /// still that Room: a Room dropped meanwhile stays dropped, and one
    /// created again under its name keeps its own record.
    pub fn commit(self) -> Result<()> {
        let _lock = lock_registry(&self.directory)?;
        same_room(&self.directory, &self.room)?;
        Ok(self.staged.replace()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_names_are_portable_file_and_layer_names() {
        for good in ["agent-a", "fix_42", "Feature.1", "a"] {
            validate_room_name(good).unwrap();
        }
        let long = "x".repeat(65);
        for bad in [
            "", ".hidden", "-x", "a/b", "a b", "con", "nul.x", "com1", "a.", &long,
        ] {
            assert!(validate_room_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(room_layer_name("agent-a"), "room/agent-a");
    }

    /// A delayed record update (a merge stages one beside its work) never
    /// resurrects a Room dropped meanwhile, nor replaces a later Room of the
    /// same name; a drop never forgets that later Room either.
    #[test]
    fn room_records_are_replaced_or_removed_only_while_the_same_room() {
        let root =
            std::env::temp_dir().join(format!("layrs-room-records-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let workspace = NativeWorkspace::initialize(&root, "Room records").unwrap();
        let step = |digit: char| {
            StepId::parse(format!("blake3:{}", digit.to_string().repeat(64))).unwrap()
        };
        let room = |worktree: &str| RoomRecord {
            name: "agent".into(),
            kind: RoomKind::Physical,
            path: root.join("agent").to_string_lossy().into_owned(),
            layer_id: LayerId::parse("layer:agent").unwrap(),
            layer_name: "room/agent".into(),
            source_layer_id: None,
            base_step_id: step('0'),
            worktree_id: Some(worktree.into()),
            ticket: None,
            created_at: worktree.into(),
            merged_step_id: None,
            merged_layer_id: None,
        };
        let merged = |room: &RoomRecord, digit: char| RoomRecord {
            merged_step_id: Some(step(digit)),
            ..room.clone()
        };
        let first = room("worktree:first");
        workspace.record_room(&first).unwrap();
        let stale = workspace.stage_room_update(&merged(&first, 'a')).unwrap();
        workspace.forget_room(&first).unwrap();
        assert!(stale.commit().is_err());
        assert!(
            workspace.room("agent").is_err(),
            "a dropped Room stays dropped"
        );

        workspace.record_room(&first).unwrap();
        let stale = workspace.stage_room_update(&merged(&first, 'b')).unwrap();
        workspace.forget_room(&first).unwrap();
        let second = room("worktree:second");
        workspace.record_room(&second).unwrap();
        assert!(stale.commit().is_err());
        assert!(workspace.update_room(&merged(&first, 'c')).is_err());
        assert!(workspace.forget_room(&first).is_err());
        assert!(workspace.room_again(&first).is_err());
        assert_eq!(workspace.room("agent").unwrap(), second);

        workspace.update_room(&merged(&second, 'd')).unwrap();
        assert_eq!(workspace.room("agent").unwrap(), merged(&second, 'd'));

        // The ticket of a new host, asked for with an older record.
        let mut read = second.clone();
        let ticket = serde_json::json!("ticket");
        workspace
            .record_room_ticket(&mut read, ticket.clone())
            .unwrap();
        let mut expected = merged(&second, 'd');
        expected.ticket = Some(ticket);
        assert_eq!(
            (&read, workspace.room("agent").unwrap()),
            (&expected, expected.clone())
        );
        drop(workspace);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A Room dropped while the registry is read leaves the others listed.
    #[cfg(unix)]
    #[test]
    fn a_record_gone_since_the_folder_was_read_is_not_a_room() {
        let root = std::env::temp_dir().join(format!("layrs-room-gone-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let workspace = NativeWorkspace::initialize(&root, "Room gone").unwrap();
        std::fs::create_dir_all(workspace.rooms_registry()).unwrap();
        // Its name is listed, its content is not there any more.
        std::os::unix::fs::symlink("dropped", workspace.rooms_registry().join("agent.json"))
            .unwrap();
        assert_eq!(workspace.rooms().unwrap(), vec![]);
        drop(workspace);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_parent_is_outside_projects_and_stable_per_space() {
        let project = default_rooms_base().unwrap().join("..").join("project");
        let a = default_rooms_parent(&project, "My Game!", "space:1").unwrap();
        let b = default_rooms_parent(&project, "My Game!", "space:1").unwrap();
        let c = default_rooms_parent(&project, "My Game!", "space:2").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        let leaf = a.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(leaf.starts_with("my-game-"), "{leaf}");
        assert!(a.parent().unwrap().ends_with("rooms"));
        #[cfg(windows)]
        {
            let base = default_rooms_base().unwrap();
            let other = if base.starts_with("C:") {
                r"Q:\work\game"
            } else {
                r"C:\work\game"
            };
            assert_eq!(
                default_rooms_parent(Path::new(other), "x", "space:1").unwrap(),
                Path::new(other).parent().unwrap().join("game.rooms")
            );
        }
    }
}
