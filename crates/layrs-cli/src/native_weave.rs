//! `layrs weave`, `layrs merge` and `layrs room merge`: one command, which
//! brings the work of a Room, a Layer or a Step into a Layer.
use crate::{
    args::{Cli, Weave},
    error::{CliError, error},
    folders::{Folder, Here},
    native_room::{self, first_paths},
    render::{Rendered, quoted},
};
use layrs_client_core::native_scm::{
    NativeAcceptedMerge, NativeClientError, NativeMerge, NativeMergePlan, NativeMergePreview,
    RoomRecord,
};
use layrs_core::scm::{LayerId, StepId};
use layrs_store_local::perf;
use serde_json::{Value, json};

/// What a merge takes, as the command line names it.
enum Named {
    Room(RoomRecord),
    Layer(LayerId),
    Step(StepId),
}

pub fn run(cli: &Cli, asked: &Weave) -> Result<Rendered, CliError> {
    // A merge reads projections: the catalog of the Store loads while the
    // folder is found.
    layrs_store_local::scm_v1::request_catalog_warmup();
    let span = perf::span("weave.here");
    let here = Here::find(&cli.root()?)?;
    drop(span);
    let (named, target) = named(&here, asked)?;
    let source = Source::read(cli, &here, named, asked.capture)?;
    let elsewhere = here.folder_of(&target)?;
    if elsewhere.is_some() {
        here.folder.workspace.release_session();
    }
    let merge = Merge {
        folder: elsewhere.as_ref().unwrap_or(&here.folder),
        elsewhere: elsewhere.is_some() || here.writable().is_err(),
        here: &here,
        target,
        source,
        captured: asked.capture,
    };
    let done = if asked.preview {
        merge.preview()
    } else {
        merge.make()
    };
    merge.folder.workspace.release_session();
    done.map_err(|e| merge.placed(e))
}

/// What to merge, and the Layer it goes to. Unless told otherwise, a Room goes to
/// its parent, and all else comes here.
fn named(here: &Here, asked: &Weave) -> Result<(Named, LayerId), CliError> {
    let of_a_room = |layer: &LayerId| {
        let mut rooms = here.rooms.iter();
        rooms.find(|room| room.layer_id == layer.as_str())
    };
    let named = match &asked.source {
        None => Named::Room(here.room.clone().ok_or_else(|| {
            CliError::usage("Say what to merge, `layrs weave ROOM`, or run this in a Room")
        })?),
        Some(name) => match here.folder.workspace.named_step(name).map_err(error)? {
            Some(step) => Named::Step(step),
            None => {
                let layer = here.layer_named(name)?;
                of_a_room(&layer).map_or(Named::Layer(layer), |room| Named::Room(room.clone()))
            }
        },
    };
    let target = match (&asked.into, &named) {
        (Some(name), _) => here.layer_named(name)?,
        (None, Named::Room(room)) => usual_target(here, room)?,
        (None, _) => own_layer(here)?,
    };
    let into = of_a_room(&target);
    Ok(match named {
        // Its parent's work, or the heads of its own Layer: nothing that a Room
        // brought to another.
        Named::Room(room)
            if into.is_some_and(|into| {
                into.layer_id == room.layer_id
                    || into.source_layer_id.as_ref() == Some(&room.layer_id)
            }) =>
        {
            let layer = LayerId::parse(room.layer_id).map_err(error)?;
            (Named::Layer(layer), target)
        }
        named => (named, target),
    })
}

fn own_layer(here: &Here) -> Result<LayerId, CliError> {
    let own = here.layer();
    own.ok_or_else(|| CliError::runtime("This folder is on no Layer"))
}

/// Where `room` goes: to its parent, from its own folder or from there. Its work
/// comes to a Room made from it.
fn usual_target(here: &Here, room: &RoomRecord) -> Result<LayerId, CliError> {
    let name = &room.name;
    let Some(parent) = room.source_layer_id.clone() else {
        return Err(CliError::usage(format!(
            "Room {name} has no parent: say where its work goes with `--into LAYER`"
        )));
    };
    let parent = LayerId::parse(parent).map_err(error)?;
    let own = own_layer(here)?;
    if here.is(room) || own == parent {
        return Ok(parent);
    }
    let made_here = here.room.as_ref();
    if made_here.is_some_and(|own| own.source_layer_id.as_ref() == Some(&room.layer_id)) {
        return Ok(own);
    }
    let (parent, own) = (here.layer_label(&parent), here.layer_label(&own));
    Err(CliError::usage(format!(
        "Room {name} comes from {parent}, and this folder is on {own}: say where its work goes with `--into {parent}` or `--into {own}`"
    )))
}

struct Source {
    /// In a sentence.
    name: String,
    /// In a command to copy.
    argument: String,
    steps: Vec<StepId>,
    /// The Room whose work it is, which records its last merge.
    room: Option<RoomRecord>,
}

impl Source {
    /// The last captured Step of a Room, as git merges the last commit of a
    /// branch: its files are not read, and edits it has not captured stay in it.
    /// `capture` captures them first.
    fn read(cli: &Cli, here: &Here, named: Named, capture: bool) -> Result<Self, CliError> {
        let _span = perf::span("weave.source");
        if capture && !matches!(named, Named::Room(_)) {
            return Err(CliError::usage(
                "--capture captures the Room to merge: this merges no Room",
            ));
        }
        let workspace = &here.folder.workspace;
        Ok(match named {
            Named::Room(mut room) => {
                let step = if capture {
                    workspace.release_session();
                    native_room::captured_step(cli, workspace, &mut room)?
                } else {
                    let worktree = native_room::worktree_of(&room)?;
                    let step = workspace.worktree_base_step(&worktree);
                    step.map_err(|e| error(format!("Room {}: {e}", room.name)))?
                };
                Self {
                    name: format!("Room {}", room.name),
                    argument: room.layer_name.clone(),
                    steps: vec![step],
                    room: Some(room),
                }
            }
            Named::Layer(layer) => {
                // This folder may have received a later one from the server.
                let elsewhere = here.folder_of(&layer)?;
                let folders = elsewhere.iter().chain([&here.folder]);
                let heads = folders.flat_map(|folder| folder.heads(&layer)).cloned();
                let steps = workspace.latest_steps(heads.collect()).map_err(error)?;
                let argument = here.layer_label(&layer);
                if steps.is_empty() {
                    let missing = format!("Layer {argument} is not visible from here");
                    return Err(CliError::runtime(missing));
                }
                Self {
                    name: format!("Layer {argument}"),
                    argument,
                    steps,
                    room: None,
                }
            }
            Named::Step(step) => Self {
                name: format!("Step {step}"),
                argument: step.to_string(),
                steps: vec![step],
                room: None,
            },
        })
    }
}

/// Steps on their way into a Layer.
struct Merge<'a> {
    here: &'a Here,
    /// Where the merge is written.
    folder: &'a Folder,
    /// That is not the folder the command runs in: no conflict is recorded there.
    elsewhere: bool,
    target: LayerId,
    source: Source,
    /// The Steps hold the files of the Room as they are now.
    captured: bool,
}

impl Merge<'_> {
    /// An error of the folder merged into, which is named unless it is this one.
    fn placed(&self, failed: CliError) -> CliError {
        let root = self.folder.root();
        if !self.elsewhere {
            return failed;
        }
        let message = if root.exists() {
            format!("In {}: {}", root.display(), failed.message)
        } else {
            format!(
                "{} is gone: its Room was just dropped. Run the command again",
                root.display()
            )
        };
        CliError { message, ..failed }
    }

    fn make(&self) -> Result<Rendered, CliError> {
        let (workspace, step) = (&self.folder.workspace, &self.source.steps[0]);
        let _turn = workspace.lock_merges().map_err(error)?;
        // As the merge before this one left it.
        let room = self.source.room.as_ref();
        let room = room.map(|room| workspace.room(&room.name)).transpose();
        let mut room = room.map_err(error)?;
        if self.is_known_merged(room.as_ref())? {
            return self.nothing_new(room, true);
        }
        let inherited = self.inherited(room.as_ref())?;
        let merge = match room.as_mut().map(|room| self.fast_forward(room)) {
            Some(Err(NativeClientError::NeedsIntegration)) | None => {
                workspace.merge_steps(&self.source.steps, &self.target, !self.elsewhere)
            }
            Some(moved) => moved.map(|materialized| NativeMerge::FastForward { materialized }),
        };
        let (how, materialized, mut data) = match merge.map_err(error)? {
            NativeMerge::NothingNew => return self.nothing_new(room, true),
            NativeMerge::Conflicts(plan, recorded) => {
                return self.conflicts(room, &plan, recorded, false);
            }
            NativeMerge::FastForward { materialized } => (
                format!("fast-forward to {step}"),
                materialized,
                json!({ "fastForward": true }),
            ),
            NativeMerge::Accepted(accepted) => (
                format!("Step {}", accepted.step_id),
                accepted.materialized,
                json!({ "weave": accepted }),
            ),
        };
        self.record(room.as_mut())?;
        let files = match (materialized, self.elsewhere) {
            (true, false) => "files updated".to_owned(),
            (true, true) => format!("files updated in {}", self.folder.root().display()),
            (false, _) => "only the Layer moved, as no folder is on it".to_owned(),
        };
        let human = format!(
            "{} merged into {} ({how}){}; {files}",
            self.source.name,
            self.target_name(),
            self.brings(inherited.as_ref()),
        );
        data["merged"] = json!(true);
        data["conflicts"] = json!([]);
        data["materialized"] = json!(materialized);
        data["inheritedStepId"] = json!(inherited);
        Ok(self.rendered(room, human, data))
    }

    /// The Layer has not moved since the Room began (or since its last merge):
    /// it advances to the Step of the Room, and only the changed files are
    /// written. Answers whether they were.
    fn fast_forward(&self, room: &mut RoomRecord) -> Result<bool, NativeClientError> {
        let (workspace, step) = (&self.folder.workspace, &self.source.steps[0]);
        let _span = perf::span("weave.fast_forward_attempt");
        let expected = room.merged_step_id.as_ref().unwrap_or(&room.base_step_id);
        let expected = StepId::parse(expected.clone())?;
        // The Room's record after a fast-forward is written and synced
        // meanwhile; it replaces the old one only once the merge succeeded.
        let merged = RoomRecord {
            merged_step_id: Some(step.to_string()),
            ..room.clone()
        };
        let (attempt, staged) = std::thread::scope(|scope| {
            let staged = scope.spawn(|| workspace.stage_room_update(&merged));
            let attempt = workspace.fast_forward_layer(&self.target, &expected, step);
            (attempt, staged.join())
        });
        let materialized = attempt?;
        if staged.is_ok_and(|staged| staged.is_ok_and(|staged| staged.commit().is_ok())) {
            *room = merged;
        }
        Ok(materialized)
    }

    fn preview(&self) -> Result<Rendered, CliError> {
        let (workspace, room) = (&self.folder.workspace, self.source.room.clone());
        if self.is_known_merged(room.as_ref())? {
            return self.nothing_new(room, false);
        }
        let inherited = self.inherited(room.as_ref())?;
        let plan = workspace.plan_merge_steps(&self.source.steps, &self.target);
        let result = match plan.map_err(error)? {
            NativeMergePlan::NothingNew => return self.nothing_new(room, false),
            NativeMergePlan::FastForward(_) => self.source.steps[0].clone(),
            NativeMergePlan::Merge(plan) if plan.plan().conflicts().is_empty() => {
                plan.plan().step().id().clone()
            }
            NativeMergePlan::Merge(plan) => return self.conflicts(room, &plan, None, true),
        };
        // The folder is not captured: say so when it has working changes.
        let dirty = workspace.is_dirty().map_err(error)?;
        let files = if dirty {
            format!(
                "; {} has working changes: the merge refuses if they touch a path it writes",
                self.folder.root().display()
            )
        } else {
            String::new()
        };
        let human = format!(
            "{} merges cleanly into {}{}{files}",
            self.source.name,
            self.target_name(),
            self.brings(inherited.as_ref()),
        );
        let data = json!({
            "merged": false,
            "conflicts": [],
            "dirty": dirty,
            "inheritedStepId": inherited,
            "resultStepId": result,
        });
        Ok(self.rendered(room, human, data))
    }

    fn target_name(&self) -> &str {
        self.folder.state.layer_name(&self.target)
    }

    fn holds(&self, step: &StepId) -> Result<bool, CliError> {
        let held = self.folder.workspace.is_held(step, Some(&self.target));
        held.map_err(error)
    }

    /// The Layer holds the Step already: it is its head, or the Room merged or
    /// began there. The record of the Room is only a hint (that merge may have
    /// gone to another Layer, or been undone): the Layer decides.
    fn is_known_merged(&self, room: Option<&RoomRecord>) -> Result<bool, CliError> {
        let [step] = self.source.steps.as_slice() else {
            return Ok(false);
        };
        let recorded =
            room.is_some_and(|room| step.as_str() == room.base_step_id || is_recorded(room, step));
        let at_head = self.folder.heads(&self.target) == [step.clone()];
        Ok((recorded || at_head) && self.holds(step)?)
    }

    /// The Step that the Room began on, if the Layer does not hold it: the
    /// unmerged work of a parent that was dropped, say.
    fn inherited(&self, room: Option<&RoomRecord>) -> Result<Option<StepId>, CliError> {
        let base = room.map(|room| StepId::parse(room.base_step_id.clone()));
        let Some(base) = base.transpose().map_err(error)? else {
            return Ok(None);
        };
        Ok((!self.holds(&base)?).then_some(base))
    }

    fn brings(&self, inherited: Option<&StepId>) -> String {
        inherited.map_or_else(String::new, |step| {
            format!(
                ", with the work it began on (Step {step}), which {} does not have",
                self.target_name()
            )
        })
    }

    /// Records the merge in the Room, unless it knows it.
    fn record(&self, room: Option<&mut RoomRecord>) -> Result<(), CliError> {
        let step = &self.source.steps[0];
        let Some(room) = room.filter(|room| !is_recorded(room, step)) else {
            return Ok(());
        };
        room.merged_step_id = Some(step.to_string());
        let recorded = self.folder.workspace.update_room(room);
        recorded.map_err(|e| error(format!("recording the merge in Room {}: {e}", room.name)))
    }

    /// `making` the merge records one that the Room does not know: it was
    /// interrupted, or made another way.
    fn nothing_new(
        &self,
        mut room: Option<RoomRecord>,
        making: bool,
    ) -> Result<Rendered, CliError> {
        if making {
            let step = self.source.steps[0].as_str();
            self.record(room.as_mut().filter(|room| step != room.base_step_id))?;
        }
        let human = format!(
            "Nothing to merge: {} has all of {}",
            self.target_name(),
            self.source.name
        );
        let data = json!({ "merged": false, "conflicts": [] });
        Ok(self.rendered(room, human, data))
    }

    /// A merge that conflicts: `recorded` in this folder, or written nowhere.
    fn conflicts(
        &self,
        room: Option<RoomRecord>,
        plan: &NativeMergePreview,
        recorded: Option<NativeAcceptedMerge>,
        preview: bool,
    ) -> Result<Rendered, CliError> {
        let state = &self.folder.state;
        let label = quoted(state.layer_label(&self.target));
        let conflicts: Vec<_> = plan.plan().conflicts().values().collect();
        let mut paths = Vec::new();
        for conflict in &conflicts {
            let places = conflict.document()["placements"].as_array();
            let places = places.into_iter().flatten();
            paths.extend(places.filter_map(|place| place["path"].as_str().map(str::to_owned)));
        }
        let (source, target) = (&self.source, self.target_name());
        let what = format!("{} conflict(s) in {}", conflicts.len(), first_paths(&paths));
        let unresolved = || self.folder.workspace.layer_conflicts(&self.target);
        let see = format!("`layrs weave conflicts --layer {label}`");
        let human = if let Some(accepted) = &recorded {
            let step = &accepted.step_id;
            format!(
                "{} merged into {target} with {what}, kept in Step {step}. The files stay as they were until the last one is resolved: see them with {see}, or go back with `layrs undo`.",
                source.name
            )
        } else if !unresolved().map_err(error)?.is_empty() {
            format!(
                "Nothing was merged: {target} has conflicts to resolve first, see {see} in {}",
                self.folder.root().display()
            )
        } else {
            let own = room.as_ref().is_some_and(|room| self.here.is(room));
            let next = if self.elsewhere && own && self.here.writable().is_ok() {
                format!(
                    "Bring {target} here first with `layrs merge {label}`, resolve, then merge again."
                )
            } else {
                let place = if self.elsewhere {
                    format!("In {}, ", self.folder.root().display())
                } else {
                    String::new()
                };
                let argument = &source.argument;
                format!("{place}`layrs weave {argument} --into {label}` records them, to resolve.")
            };
            let nothing = if preview { "" } else { " Nothing was merged." };
            format!(
                "{} does not merge cleanly into {target}: {what}.{nothing} {next}",
                source.name
            )
        };
        let conflicts: Vec<_> = conflicts
            .iter()
            .map(|conflict| conflict.document())
            .collect();
        let data = json!({ "merged": false, "conflicts": conflicts, "weave": recorded });
        Ok(self.rendered(room, human, data))
    }

    /// What happened, with the keys that every merge answers. Edits not captured
    /// are named whenever the files of the Room were not read, if they are still
    /// there: whether it has any is not known.
    fn rendered(&self, room: Option<RoomRecord>, mut human: String, mut data: Value) -> Rendered {
        if let Some(room) = room {
            if !self.captured && !room.is_gone() {
                human += &format!(
                    "\nedits not captured in Room {} are not merged (`layrs step` there, or `--capture`)",
                    room.name
                );
            }
            data["room"] = json!(room);
        }
        data["target"] = json!(self.target_name());
        data["folder"] = json!(self.folder.root());
        data["sourceHeads"] = json!(self.source.steps);
        data["captured"] = json!(self.captured);
        Rendered { human, data }
    }
}

fn is_recorded(room: &RoomRecord, step: &StepId) -> bool {
    room.merged_step_id.as_deref() == Some(step.as_str())
}
