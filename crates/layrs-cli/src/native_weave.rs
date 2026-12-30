//! `layrs weave`, `layrs merge` and `layrs room merge`: one command, which
//! brings the work of a Room, a Layer or a Step into a Layer.
use crate::{
    args::{Cli, Weave},
    error::{CliError, error},
    folders::{Folder, Here},
    native_room::{self, first_paths},
    render::Rendered,
};
use layrs_client_core::native_scm::{
    NativeAcceptedMerge, NativeClientError, NativeMerge, NativeMergePlan, NativeMergePreview,
    RoomRecord, room_on,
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
    let root = cli.root()?;
    let mut here = Here::find(&root)?;
    drop(span);
    // One merge at a time, until its end: after a wait, what was read is old.
    let _turn = if asked.preview {
        None
    } else {
        let (turn, waited) = here.folder.workspace.lock_merges().map_err(error)?;
        if waited {
            here = Here::find(&root)?;
        }
        Some(turn)
    };
    let (named, target) = named(&here, asked)?;
    let source = Source::read(cli, &here, named, &target, asked.capture)?;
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
    };
    let done = match &merge.source.stopped {
        Some(why) => merge.refused(&merge.source.room, why.clone()),
        None if asked.preview => merge.preview(),
        None => merge.make(),
    };
    merge.folder.workspace.release_session();
    done.map_err(|e| merge.placed(e))
}

/// What to merge, and the Layer it goes to. Unless told otherwise, a Room goes to
/// its parent, and all else comes here.
fn named(here: &Here, asked: &Weave) -> Result<(Named, LayerId), CliError> {
    let of_a_room = |layer: &LayerId| room_on(&here.rooms, layer);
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
            if into.is_some_and(|into| into.layer_id == room.layer_id || into.is_from(&room)) =>
        {
            (Named::Layer(room.layer_id), target)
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
    let own = own_layer(here)?;
    if here.is(room) || own == parent {
        return Ok(parent);
    }
    if here.room.as_ref().is_some_and(|own| own.is_from(room)) {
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
    /// None for a Step.
    layer: Option<LayerId>,
    steps: Vec<StepId>,
    /// The Room whose work it is, which records its last merge.
    room: Option<RoomRecord>,
    /// The Room whose files were not read: whether it has edits is not known.
    unread: Option<String>,
    /// Whether its files were captured first, in a new Step.
    captured: bool,
    /// Why nothing of the Room can be merged: its Layer has conflicts.
    stopped: Option<String>,
}

impl Source {
    /// The last captured Step of a Room, as git merges the last commit of a
    /// branch: its files are not read, and edits it has not captured stay in it.
    /// `capture` captures them first.
    fn read(
        cli: &Cli,
        here: &Here,
        named: Named,
        target: &LayerId,
        capture: bool,
    ) -> Result<Self, CliError> {
        let _span = perf::span("weave.source");
        if capture && !matches!(named, Named::Room(_)) {
            return Err(CliError::usage(
                "--capture is for a Room that is merged: capture this work with `layrs step` in its own folder",
            ));
        }
        let workspace = &here.folder.workspace;
        let unread = |room: &RoomRecord| (!capture && !room.is_gone()).then(|| room.name.clone());
        Ok(match named {
            Named::Room(mut room) => {
                let mut captured = false;
                let mut last_step = || {
                    if capture {
                        workspace.release_session();
                        let step = native_room::step(cli, workspace, &mut room)?;
                        captured = step["changed"] == true;
                    }
                    native_room::step_to_merge(workspace, &room)
                };
                let (steps, stopped) = match last_step() {
                    Ok(step) => (vec![step], None),
                    Err(failed) => {
                        let heads = workspace.latest_heads(&room.layer_id, &[]);
                        let heads = heads.map_err(error)?;
                        if workspace.conflicts_at(&heads).map_err(error)?.is_empty() {
                            return Err(failed);
                        }
                        (heads, Some(failed.message))
                    }
                };
                Self {
                    captured,
                    stopped,
                    name: format!("Room {}", room.name),
                    layer: Some(room.layer_id.clone()),
                    steps,
                    unread: unread(&room),
                    room: Some(room),
                }
            }
            Named::Layer(layer) => {
                let project = here.project()?;
                let there = project.as_ref().map(|project| project.heads(&layer));
                let there = there.unwrap_or_default();
                let steps = workspace.latest_heads(&layer, there);
                let steps = steps.map_err(error)?;
                let label = here.layer_label(&layer);
                if steps.is_empty() {
                    let missing = format!("Layer {label} is not visible from here");
                    return Err(CliError::runtime(missing));
                }
                let room = room_on(&here.rooms, &layer).filter(|_| layer != *target);
                Self {
                    name: format!("Layer {label}"),
                    layer: Some(layer),
                    steps,
                    unread: room.and_then(unread),
                    captured: false,
                    stopped: None,
                    room: None,
                }
            }
            Named::Step(step) => Self {
                name: format!("Step {step}"),
                layer: None,
                steps: vec![step],
                unread: None,
                captured: false,
                stopped: None,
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
        let (how, materialized, mut data) = match merge {
            Err(NativeClientError::Refused(rule)) => return self.refused(&room, rule),
            Err(failed) => return Err(error(failed)),
            Ok(NativeMerge::NothingNew) => return self.nothing_new(room, true),
            Ok(NativeMerge::Conflicts(plan, recorded)) => {
                return self.conflicts(room, &plan, recorded, false);
            }
            Ok(NativeMerge::FastForward { materialized }) => (
                format!("fast-forward to {step}"),
                materialized,
                json!({ "fastForward": true }),
            ),
            Ok(NativeMerge::Accepted(accepted)) => (
                format!("Step {}", accepted.step_id),
                accepted.materialized,
                json!({ "weave": accepted }),
            ),
        };
        self.record(room.as_mut())?;
        let files = match (materialized, self.elsewhere) {
            (true, false) => "files updated".to_owned(),
            (true, true) => format!(
                "files updated in {}, where `layrs undo` takes it back",
                self.folder.root().display()
            ),
            (false, false) => "only the Layer moved, as no folder is on it".to_owned(),
            (false, true) => format!(
                "only the Layer moved, as no folder is on it: `layrs undo` in {} takes it back",
                self.folder.root().display()
            ),
        };
        let human = format!(
            "{} merged into {} ({how}){}; {files}",
            self.source.name,
            self.target_label(),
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
        let expected = room.merged_into(&self.target);
        let expected = expected.unwrap_or(&room.base_step_id).clone();
        if self.folder.heads(&self.target) != std::slice::from_ref(&expected) {
            return Err(NativeClientError::NeedsIntegration);
        }
        // The Room's record after a fast-forward is written and synced
        // meanwhile; it replaces the old one only once the merge succeeded.
        let merged = self.recorded(room);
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
        let result = match plan {
            Err(NativeClientError::Refused(rule)) => return self.refused(&room, rule),
            Err(failed) => return Err(error(failed)),
            Ok(NativeMergePlan::NothingNew) => return self.nothing_new(room, false),
            Ok(NativeMergePlan::FastForward(_)) => self.source.steps[0].clone(),
            Ok(NativeMergePlan::Merge(plan)) if plan.plan().conflicts().is_empty() => {
                plan.plan().step().id().clone()
            }
            Ok(NativeMergePlan::Merge(plan)) => return self.conflicts(room, &plan, None, true),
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
            self.target_label(),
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

    /// The target in a sentence, and in a command to copy.
    fn target_label(&self) -> String {
        self.here.layer_label(&self.target)
    }

    fn holds(&self, step: &StepId) -> Result<bool, CliError> {
        let heads = self.folder.heads(&self.target);
        self.folder.workspace.is_held(step, heads).map_err(error)
    }

    /// The Layer holds the Step already: it is its head, or the Room merged or
    /// began there. The record of the Room is only a hint (that merge may have
    /// gone to another Layer, or been undone): the Layer decides.
    fn is_known_merged(&self, room: Option<&RoomRecord>) -> Result<bool, CliError> {
        let [step] = self.source.steps.as_slice() else {
            return Ok(false);
        };
        let recorded =
            room.is_some_and(|room| *step == room.base_step_id || self.is_recorded(room));
        let at_head = self.folder.heads(&self.target) == [step.clone()];
        Ok((recorded || at_head) && self.holds(step)?)
    }

    /// The Step that the Room began on, if the Layer does not hold it: the
    /// unmerged work of a parent that was dropped, say.
    fn inherited(&self, room: Option<&RoomRecord>) -> Result<Option<StepId>, CliError> {
        let Some(base) = room.map(|room| &room.base_step_id) else {
            return Ok(None);
        };
        Ok((!self.holds(base)?).then(|| base.clone()))
    }

    /// What a clean merge does besides, in its sentence.
    fn brings(&self, inherited: Option<&StepId>) -> String {
        let mut brings = inherited.map_or_else(String::new, |step| {
            let target = self.target_label();
            format!(", with the work it began on (Step {step}), new to {target}")
        });
        let folder = self.folder;
        if folder.active_layer() == Some(&self.target) && folder.state.conflicted() {
            brings += ", which resolves the conflicts there";
        }
        brings
    }

    fn is_recorded(&self, room: &RoomRecord) -> bool {
        room.merged_into(&self.target) == Some(&self.source.steps[0])
    }

    /// `room`, once merged.
    fn recorded(&self, room: &RoomRecord) -> RoomRecord {
        RoomRecord {
            merged_step_id: Some(self.source.steps[0].clone()),
            merged_layer_id: Some(self.target.clone()),
            ..room.clone()
        }
    }

    /// Records the merge in the Room, unless it knows it.
    fn record(&self, room: Option<&mut RoomRecord>) -> Result<(), CliError> {
        let Some(room) = room.filter(|room| !self.is_recorded(room)) else {
            return Ok(());
        };
        *room = self.recorded(room);
        let recorded = self.folder.workspace.update_room(room);
        recorded.map_err(|e| error(format!("recording the merge in Room {}: {e}", room.name)))
    }

    /// `making` the merge records one that the Room does not know: it was
    /// interrupted, or made another way. One that left conflicts to resolve is
    /// not made yet.
    fn nothing_new(
        &self,
        mut room: Option<RoomRecord>,
        making: bool,
    ) -> Result<Rendered, CliError> {
        if let Some(refused) = self.unresolved(&room)? {
            return Ok(refused);
        }
        if making {
            let step = &self.source.steps[0];
            self.record(room.as_mut().filter(|room| *step != room.base_step_id))?;
        }
        let human = format!(
            "Nothing to merge: {} has all of {}",
            self.target_label(),
            self.source.name
        );
        let data = json!({ "merged": false, "conflicts": [] });
        Ok(self.rendered(room, human, data))
    }

    /// A merge that the conflicts of one side stop, by the `rule` they break.
    fn refused(&self, room: &Option<RoomRecord>, rule: String) -> Result<Rendered, CliError> {
        if let Some(refused) = self.unresolved(room)? {
            return Ok(refused);
        }
        let brought = self.folder.workspace.conflicts_at(&self.source.steps);
        let brought = brought.map_err(error)?;
        if brought.is_empty() {
            return Err(error(NativeClientError::Refused(rule)));
        }
        let layer = self.source.layer.as_ref();
        let place = layer.map(|layer| (layer, self.here.folder_of(layer)));
        let first = match place {
            Some((layer, Ok(elsewhere))) => {
                self.to_resolve(layer, elsewhere.as_ref().unwrap_or(&self.here.folder))
            }
            // A Step, or a folder that cannot be opened.
            _ => format!(
                "{} has conflicts to resolve first ({rule})",
                self.source.name
            ),
        };
        Ok(self.nothing_merged(room, &first, &brought))
    }

    /// The answer to a merge that the `conflicts` of one side stop.
    fn nothing_merged(
        &self,
        room: &Option<RoomRecord>,
        first: &str,
        conflicts: &[Value],
    ) -> Rendered {
        let conflicts = conflicts.iter().map(|conflict| &conflict["document"]);
        let conflicts: Vec<_> = conflicts.collect();
        let data = json!({ "merged": false, "conflicts": conflicts });
        self.rendered(room.clone(), format!("Nothing was merged: {first}"), data)
    }

    /// The answer to any merge into a Layer that has conflicts to resolve first.
    fn unresolved(&self, room: &Option<RoomRecord>) -> Result<Option<Rendered>, CliError> {
        let (folder, target) = (self.folder, &self.target);
        let state = folder.workspace.state().map_err(error)?;
        if folder.active_layer() == Some(target) && !state.conflicted() {
            return Ok(None);
        }
        let conflicts = folder.workspace.layer_conflicts(target).map_err(error)?;
        if conflicts.is_empty() {
            return Ok(None);
        }
        let first = self.to_resolve(target, folder);
        Ok(Some(self.nothing_merged(room, &first, &conflicts)))
    }

    fn to_resolve(&self, layer: &LayerId, folder: &Folder) -> String {
        let (layer, root) = (self.here.layer_label(layer), folder.root().display());
        format!(
            "Layer {layer} has conflicts to resolve first, see `layrs weave conflicts --layer {layer}` in {root}"
        )
    }

    /// A merge that conflicts: `recorded` in this folder, or written nowhere.
    fn conflicts(
        &self,
        room: Option<RoomRecord>,
        plan: &NativeMergePreview,
        recorded: Option<NativeAcceptedMerge>,
        preview: bool,
    ) -> Result<Rendered, CliError> {
        if recorded.is_none() {
            if let Some(refused) = self.unresolved(&room)? {
                return Ok(refused);
            }
        }
        let conflicts: Vec<_> = plan.plan().conflicts().values().collect();
        let mut paths = Vec::new();
        for conflict in &conflicts {
            let places = conflict.document()["placements"].as_array();
            let places = places.into_iter().flatten();
            paths.extend(places.filter_map(|place| place["path"].as_str().map(str::to_owned)));
        }
        paths.sort_unstable();
        let (source, target) = (&self.source, self.target_label());
        let mut what = format!("{} conflict(s) in {}", conflicts.len(), first_paths(&paths));
        let brought = self.folder.workspace.conflicts_at(&source.steps);
        if !brought.map_err(error)?.is_empty() {
            what += &format!(
                " (some come from {}, which has conflicts to resolve)",
                source.name
            );
        }
        let human = if let Some(accepted) = &recorded {
            let step = &accepted.step_id;
            let files = if self.folder.active_layer() == Some(&self.target) {
                " The files stay as they were until the last one is resolved."
            } else {
                ""
            };
            let captured = match plan.plan().target_heads() {
                [edits] if self.folder.heads(&self.target) != std::slice::from_ref(edits) => {
                    format!(" The edits of this folder were captured first, in Step {edits}.")
                }
                _ => String::new(),
            };
            format!(
                "{} merged into {target} with {what}, kept in Step {step}.{captured}{files} See them with `layrs weave conflicts --layer {target}`, or go back with `layrs undo`.",
                source.name
            )
        } else {
            let leaves = self.elsewhere && self.here.writable().is_ok();
            let own = room.as_ref().filter(|room| leaves && self.here.is(room));
            let next = if let Some(own) = own {
                // Only the work of its parent comes here unasked.
                let from_parent = own.source_layer_id.as_ref() == Some(&self.target);
                let into = if from_parent {
                    String::new()
                } else {
                    format!(" --into {}", own.layer_name)
                };
                format!(
                    "Bring {target} here first with `layrs merge {target}{into}`, resolve, then merge again."
                )
            } else {
                let place = if self.elsewhere {
                    format!("In {}, ", self.folder.root().display())
                } else {
                    String::new()
                };
                let named = match &source.layer {
                    Some(layer) => self.here.layer_label(layer),
                    None => source.steps[0].to_string(),
                };
                format!("{place}`layrs weave {named} --into {target}` records them, to resolve.")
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

    /// What happened, with the keys that every merge answers.
    fn rendered(&self, room: Option<RoomRecord>, mut human: String, mut data: Value) -> Rendered {
        let clean = data["conflicts"] == json!([]);
        if let Some(name) = self.source.unread.as_ref().filter(|_| clean) {
            let capture = if room.is_some() {
                ", or `--capture`"
            } else {
                ""
            };
            human += &format!(
                "\nEdits not captured in Room {name}, if any, are not merged (`layrs step` there{capture})"
            );
        }
        if let Some(room) = room {
            data["room"] = json!(room);
        }
        data["target"] = json!(self.folder.state.layer_name(&self.target));
        data["folder"] = json!(self.folder.root());
        data["sourceHeads"] = json!(self.source.steps);
        data["captured"] = json!(self.source.captured);
        Rendered { human, data }
    }
}
