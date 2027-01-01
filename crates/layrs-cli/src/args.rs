mod blocks;
mod git;
pub(crate) mod offline;
mod room;
mod vfs;
mod worktree;
pub use blocks::BlockChoice;
pub use offline::OfflineCommand;
pub use room::{RoomCommand, RoomLocationAction};
use std::fmt;
use std::path::{Path, PathBuf};
pub use vfs::VfsCommand;
pub use worktree::WorktreeCommand;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    pub globals: GlobalFlags,
    pub command: CliCommand,
}
impl Cli {
    /// Where the command runs: `--space`, else the current folder.
    pub(crate) fn root(&self) -> Result<PathBuf, crate::error::CliError> {
        match &self.globals.space {
            Some(space) => {
                let mut root = crate::input::absolute(space)?;
                let is_file = std::fs::symlink_metadata(&root).is_ok_and(|found| found.is_file());
                if is_file && std::fs::symlink_metadata(space).is_err() {
                    // `FILE/`, or `FILE/.`, which the system refuses, and not `FILE`.
                    root.push("");
                }
                Ok(root)
            }
            None => std::env::current_dir().map_err(crate::error::error),
        }
    }

    /// Where the project is looked for from: `root`, with a `/` at its end unless
    /// `--space`, as it was given, names something else than a folder. A file that
    /// takes the place of a folder is then refused.
    pub(crate) fn start(&self, root: &Path) -> PathBuf {
        let named = self.globals.space.as_ref().map(std::fs::symlink_metadata);
        match named {
            Some(Ok(named)) if !named.is_dir() => root.to_path_buf(),
            _ => root.join(""),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlobalFlags {
    pub space: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Offline(OfflineCommand),
    Vfs(VfsCommand),
    Worktree(WorktreeCommand),
    Room(RoomCommand),
    ResolveBlock {
        layer: String,
        conflict: String,
        block: String,
        choice: BlockChoice,
        preview: bool,
        expected_operation: Option<String>,
        expected_step: Option<String>,
    },
    LocalIdentity {
        actor: Option<String>,
        device: Option<String>,
        name: Option<String>,
    },
    Doctor,
    Compact {
        resume: bool,
    },
    Maintenance,
    ConflictVariant {
        layer: String,
        conflict: String,
        /// The merged text with its open blocks when there is none.
        term: Option<String>,
        against: Option<String>,
        /// Where it goes, rather than on the screen.
        output: Option<PathBuf>,
    },
    ResolveFile {
        layer: String,
        conflict: String,
        file: PathBuf,
        /// `None` to keep the mode that the versions of the file agree on.
        executable: Option<bool>,
        preview: bool,
    },
    ResolveTerm {
        layer: String,
        conflict: String,
        term: String,
        preview: bool,
    },
    History {
        selector: String,
        path: Option<String>,
        actor: Option<String>,
        since: Option<String>,
        until: Option<String>,
        cursor: Option<String>,
        limit: u32,
    },
    OperationHistory {
        search: String,
        actor: Option<String>,
        since: Option<String>,
        until: Option<String>,
        cursor: Option<String>,
        limit: u32,
    },
    Rewrite {
        kind: String,
        source: String,
        mainline: Option<String>,
        preview: bool,
    },
    Remote {
        args: Vec<String>,
    },
    Partial {
        args: Vec<String>,
    },
    /// `topic`: the command asked about, or nothing.
    Help {
        topic: Vec<String>,
    },
    Init {
        name: String,
        path: Option<PathBuf>,
    },
    /// `full`: read every file instead of trusting the change index.
    Step {
        full: bool,
    },
    GitImport {
        source: PathBuf,
        dry_run: bool,
        timeout_seconds: u32,
        references: Vec<String>,
    },
    GitScanCache {
        source: PathBuf,
        output: PathBuf,
        timeout_seconds: u32,
        references: Vec<String>,
    },
    GitImportCache {
        checkpoint: PathBuf,
        digest: String,
        dry_run: bool,
        timeout_seconds: u32,
    },
    GitExport {
        destination: PathBuf,
        snapshot: Option<String>,
        resume: bool,
        timeout_seconds: u32,
        references: Vec<String>,
    },
    Restore {
        step: String,
        path: Option<String>,
        preview: bool,
        expected: Option<String>,
    },
    RestoreView {
        operation: String,
        preview: bool,
        expected: Option<String>,
    },
    Undo,
    Redo {
        operation: Option<String>,
    },
    Recover,
    Markers,
    MarkerCreate {
        name: String,
    },
    MarkerHide {
        id: String,
    },
    MarkerShow {
        id: String,
    },
    Releases,
    ReleaseCreate {
        version: String,
    },
    Diff {
        step_id: Option<String>,
        stat: bool,
        name_only: bool,
        window: Option<Window>,
    },
    Timeline {
        limit: Option<u32>,
    },
    Status {
        full: bool,
    },
    Layers,
    LayerUse {
        name_or_id: String,
    },
    LayerCreate {
        name: String,
    },
    Weave(Weave),
    Conflicts {
        layer: Option<String>,
    },
}

/// A merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Weave {
    /// A Room, a Layer or a Step; else the Room it is run in.
    pub source: Option<String>,
    /// The Layer to merge into; else that of the parent of the Room, or of the
    /// folder.
    pub into: Option<String>,
    pub preview: bool,
    /// Capture the files of the Room first; else its last captured Step is
    /// merged, as git merges the last commit of a branch.
    pub capture: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub start: u32,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliParseError {
    message: String,
}

impl CliParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The help of `command`, printed below it, says the rest.
    fn misused(command: &str) -> Self {
        Self::new(format!(
            "missing or wrong arguments: see `layrs help {command}`"
        ))
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for CliParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for CliParseError {}

pub fn parse_args<I, S>(args: I) -> Result<Cli, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = args.into_iter().map(Into::into).collect::<Vec<_>>();
    let globals = take_global_flags(&mut args)?;

    let is_merge = is_merge(&args);
    let asked = args.first().is_none_or(|first| first == "help");
    if asked || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        let topic = args.into_iter().skip(usize::from(asked));
        let topic = topic.filter(|word| !word.starts_with('-') && word != "help");
        let is_room = |word: &str| matches!(word, "loom" | "worktree");
        let topic = topic.map(|word| if is_room(&word) { "room".into() } else { word });
        let mut topic: Vec<String> = topic.collect();
        if topic.starts_with(&["room".into(), "merge".into()]) {
            topic.remove(0);
        }
        if is_merge {
            topic.truncate(1); // what it takes is no command of its own
        }
        return Ok(Cli {
            globals,
            command: CliCommand::Help { topic },
        });
    }

    let command_name = args.remove(0);
    let command = match command_name.as_str() {
        "resolve-block" => blocks::parse(args)?,
        "conflict-variant" => parse_conflict_variant(args)?,
        "resolve-file" => parse_resolve_file(args)?,
        "resolve-term" => parse_resolve_term(args)?,
        "operation-history" => parse_operation_history(args)?,
        "history" => parse_history(args)?,
        "replay" | "revert" | "squash" => parse_rewrite(command_name, args)?,
        "identity" => parse_identity(args)?,
        "remote" => CliCommand::Remote { args },
        // "room" is the product name (ADR 0025); "loom" and the historical
        // "worktree" are accepted aliases.
        "room" | "loom" | "worktree" => room::parse(&command_name, args)?,
        "vfs" => CliCommand::Vfs(vfs::parse(args)?),
        "partial" if args.first().is_some_and(|arg| arg == "offline") => {
            CliCommand::Offline(offline::parse(args.into_iter().skip(1).collect())?)
        }
        "partial" => CliCommand::Partial { args },
        "init" => parse_init(args)?,
        "step" => CliCommand::Step {
            full: parse_full_flag(args)?,
        },
        "doctor" => parse_no_extra(args, CliCommand::Doctor)?,
        "compact" => {
            let resume = take_bool_flag(&mut args, "--resume")?;
            parse_no_extra(args, CliCommand::Compact { resume })?
        }
        "maintenance" => parse_no_extra(args, CliCommand::Maintenance)?,
        "git" => git::parse(args)?,
        "restore" => {
            let (preview, expected) = take_restore_options(&mut args)?;
            CliCommand::Restore {
                path: take_string_option(&mut args, "--path")?,
                step: take_required_positional(args, "STEP_OR_REFERENCE", "restore")?,
                preview,
                expected,
            }
        }
        "restore-view" => {
            let (preview, expected) = take_restore_options(&mut args)?;
            CliCommand::RestoreView {
                operation: take_required_positional(args, "OPERATION_ID", "restore-view")?,
                preview,
                expected,
            }
        }
        "undo" => parse_no_extra(args, CliCommand::Undo)?,
        "redo" => match args.as_slice() {
            [] => CliCommand::Redo { operation: None },
            [operation] => CliCommand::Redo {
                operation: Some(operation.clone()),
            },
            _ => return Err(CliParseError::misused("redo")),
        },
        "recover" => parse_no_extra(args, CliCommand::Recover)?,
        "markers" => parse_no_extra(args, CliCommand::Markers)?,
        "marker" => match args.as_slice() {
            [action, name] if action == "create" => CliCommand::MarkerCreate { name: name.clone() },
            [action, id] if action == "hide" => CliCommand::MarkerHide { id: id.clone() },
            [action, id] if action == "show" => CliCommand::MarkerShow { id: id.clone() },
            _ => return Err(CliParseError::misused("marker")),
        },
        "releases" => parse_no_extra(args, CliCommand::Releases)?,
        "release" => match args.as_slice() {
            [action, version] if action == "create" => CliCommand::ReleaseCreate {
                version: version.clone(),
            },
            _ => return Err(CliParseError::misused("release")),
        },
        "diff" => parse_diff(args)?,
        "timeline" => parse_timeline(args)?,
        "status" => CliCommand::Status {
            full: parse_full_flag(args)?,
        },
        // Account commands are aliases of their `layrs remote` form.
        "login" | "whoami" | "logout" => CliCommand::Remote {
            args: std::iter::once(command_name.clone()).chain(args).collect(),
        },
        "layers" => parse_no_extra(args, CliCommand::Layers)?,
        "layer" => parse_layer(args)?,
        "weave" => parse_weave(args)?,
        "merge" => parse_merge(args)?,
        "conflict" => parse_conflict(args)?,
        _ => {
            return Err(CliParseError::new(format!(
                "unknown command `{command_name}`: `layrs help` lists them"
            )));
        }
    };

    Ok(Cli { globals, command })
}

mod help;
pub use help::{usage, usage_for, usage_of};

fn take_layer(args: &mut Vec<String>, command: &str) -> Result<String, CliParseError> {
    take_string_option(args, "--layer")?
        .ok_or_else(|| CliParseError::new(format!("{command} requires --layer LAYER")))
}

fn parse_conflict_variant(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let layer = take_layer(&mut args, "conflict-variant")?;
    let against = take_string_option(&mut args, "--against")?;
    let output = take_string_option(&mut args, "--output")?;
    let (conflict, term) = match args.as_slice() {
        [conflict] if against.is_none() => (conflict, None),
        [conflict, term] if output.is_none() || against.is_none() => (conflict, Some(term)),
        _ => {
            return Err(CliParseError::new(
                "usage: conflict-variant CONFLICT_ID [TERM_ID] [--output FILE | --against TERM_ID] --layer LAYER",
            ));
        }
    };
    Ok(CliCommand::ConflictVariant {
        layer,
        conflict: conflict.clone(),
        term: term.cloned(),
        against,
        output: output.map(PathBuf::from),
    })
}

fn parse_resolve_file(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let layer = take_layer(&mut args, "resolve-file")?;
    let is = take_bool_flag(&mut args, "--executable")?;
    let is_not = take_bool_flag(&mut args, "--not-executable")?;
    let preview = take_bool_flag(&mut args, "--preview")?;
    let ([conflict, file], false) = (args.as_slice(), is && is_not) else {
        return Err(CliParseError::new(
            "usage: resolve-file CONFLICT_ID FILE --layer LAYER [--executable|--not-executable] [--preview]",
        ));
    };
    Ok(CliCommand::ResolveFile {
        layer,
        conflict: conflict.clone(),
        file: PathBuf::from(file),
        executable: (is || is_not).then_some(is),
        preview,
    })
}

fn parse_resolve_term(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let preview = take_bool_flag(&mut args, "--preview")?;
    let layer = take_layer(&mut args, "resolve-term")?;
    let [conflict, term] = args.as_slice() else {
        return Err(CliParseError::new(
            "usage: resolve-term CONFLICT_ID TERM_ID --layer LAYER [--preview]",
        ));
    };
    Ok(CliCommand::ResolveTerm {
        layer,
        conflict: conflict.clone(),
        term: term.clone(),
        preview,
    })
}

fn take_page_size(args: &mut Vec<String>) -> Result<u32, CliParseError> {
    take_string_option(args, "--limit")?.map_or(Ok(50), |v| parse_u32_option("--limit", &v))
}

fn parse_operation_history(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let command = CliCommand::OperationHistory {
        search: take_string_option(&mut args, "--search")?.unwrap_or_default(),
        actor: take_string_option(&mut args, "--actor")?,
        since: take_string_option(&mut args, "--since")?,
        until: take_string_option(&mut args, "--until")?,
        cursor: take_string_option(&mut args, "--cursor")?,
        limit: take_page_size(&mut args)?,
    };
    parse_no_extra(args, command)
}

fn parse_history(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    Ok(CliCommand::History {
        path: take_string_option(&mut args, "--path")?,
        actor: take_string_option(&mut args, "--actor")?,
        since: take_string_option(&mut args, "--since")?,
        until: take_string_option(&mut args, "--until")?,
        cursor: take_string_option(&mut args, "--cursor")?,
        limit: take_page_size(&mut args)?,
        selector: take_required_positional(args, "STEP_OR_REFERENCE", "history")?,
    })
}

fn parse_rewrite(kind: String, mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let preview = take_bool_flag(&mut args, "--preview")?;
    let mainline = take_string_option(&mut args, "--mainline")?;
    if kind == "squash" && mainline.is_some() {
        return Err(CliParseError::new("squash does not accept --mainline"));
    }
    let source = take_required_positional(args, "STEP_OR_REFERENCE", &kind)?;
    Ok(CliCommand::Rewrite {
        kind,
        source,
        mainline,
        preview,
    })
}

fn parse_identity(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let actor = take_string_option(&mut args, "--actor")?;
    let device = take_string_option(&mut args, "--device")?;
    let name = take_string_option(&mut args, "--name")?;
    if actor.is_none() && (device.is_some() || name.is_some()) {
        return Err(CliParseError::new(
            "identity configuration requires --actor ACTOR_ID",
        ));
    }
    let command = CliCommand::LocalIdentity {
        actor,
        device,
        name,
    };
    parse_no_extra(args, command)
}

/// `--preview`, or what a preview printed to restore exactly that.
fn take_restore_options(args: &mut Vec<String>) -> Result<(bool, Option<String>), CliParseError> {
    let preview = take_bool_flag(args, "--preview")?;
    let expected = take_string_option(args, "--expected")?;
    if preview && expected.is_some() {
        return Err(CliParseError::new(
            "--preview and --expected are mutually exclusive",
        ));
    }
    Ok((preview, expected))
}

/// The answer to `continue` and `abort`, which other tools need after a conflict.
const NO_CONFLICT_SESSION: &str = "A conflict is a Step, not a session to continue or abort. List it with weave conflicts, then use resolve-term, resolve-file or resolve-block: the last resolution installs the result. To leave it, use undo.";

fn parse_conflict(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let Some(subcommand) = args.first().cloned() else {
        return Err(CliParseError::misused("conflict"));
    };
    args.remove(0);

    match subcommand.as_str() {
        "list" | "status" => parse_conflicts(args),
        "continue" | "abort" => Err(CliParseError::new(NO_CONFLICT_SESSION)),
        _ => Err(CliParseError::new(format!(
            "unknown conflict command `{subcommand}`; expected list or status"
        ))),
    }
}

fn parse_conflicts(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let layer = take_string_option(&mut args, "--layer")?;
    parse_no_extra(args, CliCommand::Conflicts { layer })
}

/// A Layer may be named `status`: only its merge takes `--into`.
fn is_merge(args: &[String]) -> bool {
    args.iter().any(|arg| arg.starts_with("--into"))
}

fn parse_weave(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let is_merge = is_merge(&args);
    match args.first().map(String::as_str).filter(|_| !is_merge) {
        Some("status" | "conflicts") => {
            args.remove(0);
            parse_conflicts(args)
        }
        Some("continue" | "abort") => Err(CliParseError::new(NO_CONFLICT_SESSION)),
        _ => parse_merge(args),
    }
}

fn parse_merge(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let preview = take_bool_flag(&mut args, "--preview")?;
    let capture = take_bool_flag(&mut args, "--capture")?;
    if preview && capture {
        return Err(CliParseError::new(
            "--preview writes nothing, and --capture makes a Step: give one of them",
        ));
    }
    let into = take_string_option(&mut args, "--into")?;
    let source = take_optional_positional(args, "ROOM, LAYER or STEP", "weave")?;
    Ok(CliCommand::Weave(Weave {
        source,
        into,
        preview,
        capture,
    }))
}

fn parse_init(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let path = take_path_option(&mut args, "--path")?;
    let name = take_required_positional(args, "Space Name", "init")?;
    Ok(CliCommand::Init { name, path })
}

fn parse_diff(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let stat = take_bool_flag(&mut args, "--stat")?;
    let name_only = take_bool_flag(&mut args, "--name-only")?;
    let window = take_string_option(&mut args, "--window")?
        .map(|value| parse_window(&value))
        .transpose()?;
    let step_id = take_optional_positional(args, "STEP_ID", "diff")?;

    Ok(CliCommand::Diff {
        step_id,
        stat,
        name_only,
        window,
    })
}

fn parse_timeline(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let limit = take_string_option(&mut args, "--limit")?
        .map(|value| parse_u32_option("--limit", &value))
        .transpose()?;
    parse_no_extra(args, CliCommand::Timeline { limit })
}

fn parse_layer(mut args: Vec<String>) -> Result<CliCommand, CliParseError> {
    let Some(subcommand) = args.first().cloned() else {
        return Err(CliParseError::misused("layer"));
    };
    args.remove(0);

    match subcommand.as_str() {
        "use" => {
            let name_or_id = take_required_positional(args, "NAME_OR_ID", "layer use")?;
            Ok(CliCommand::LayerUse { name_or_id })
        }
        "create" => {
            let name = take_required_positional(args, "NAME", "layer create")?;
            Ok(CliCommand::LayerCreate { name })
        }
        _ => Err(CliParseError::new(format!(
            "unknown layer command `{subcommand}`; expected use or create"
        ))),
    }
}

/// An optional `--full` (read every file, ADR 0025) and nothing else.
fn parse_full_flag(args: Vec<String>) -> Result<bool, CliParseError> {
    match args.as_slice() {
        [] => Ok(false),
        [flag] if flag == "--full" => Ok(true),
        [other, ..] => Err(CliParseError::new(format!("unexpected argument `{other}`"))),
    }
}

fn parse_no_extra(args: Vec<String>, command: CliCommand) -> Result<CliCommand, CliParseError> {
    if args.is_empty() {
        Ok(command)
    } else {
        Err(CliParseError::new(format!(
            "unexpected argument `{}`",
            args[0]
        )))
    }
}

fn take_global_flags(args: &mut Vec<String>) -> Result<GlobalFlags, CliParseError> {
    Ok(GlobalFlags {
        space: take_path_option(args, "--space")?,
        json: take_bool_flag(args, "--json")?,
    })
}

fn take_optional_positional(
    args: Vec<String>,
    name: &str,
    command: &str,
) -> Result<Option<String>, CliParseError> {
    match args.as_slice() {
        [] => Ok(None),
        [value] if !value.starts_with("--") => Ok(Some(value.clone())),
        [unexpected] => Err(CliParseError::new(format!(
            "unexpected argument `{unexpected}` for `layrs {command}`"
        ))),
        _ => Err(CliParseError::new(format!(
            "too many arguments for `layrs {command}`; expected optional {name}"
        ))),
    }
}

fn take_required_positional(
    args: Vec<String>,
    name: &str,
    command: &str,
) -> Result<String, CliParseError> {
    match args.as_slice() {
        [value] if !value.starts_with("--") => Ok(value.clone()),
        [] => Err(CliParseError::new(format!(
            "missing {name} for `layrs {command}`"
        ))),
        [unexpected] => Err(CliParseError::new(format!(
            "unexpected argument `{unexpected}` for `layrs {command}`"
        ))),
        _ => Err(CliParseError::new(format!(
            "too many arguments for `layrs {command}`; expected {name}"
        ))),
    }
}

fn take_bool_flag(args: &mut Vec<String>, flag: &str) -> Result<bool, CliParseError> {
    let mut found = false;
    let mut index = 0;

    while index < args.len() {
        if args[index] == flag {
            if found {
                return Err(CliParseError::new(format!("duplicate `{flag}` option")));
            }
            found = true;
            args.remove(index);
        } else if args[index].starts_with(&format!("{flag}=")) {
            return Err(CliParseError::new(format!(
                "`{flag}` does not accept a value"
            )));
        } else {
            index += 1;
        }
    }

    Ok(found)
}

fn take_path_option(args: &mut Vec<String>, flag: &str) -> Result<Option<PathBuf>, CliParseError> {
    take_string_option(args, flag).map(|value| value.map(PathBuf::from))
}

fn take_string_option(args: &mut Vec<String>, flag: &str) -> Result<Option<String>, CliParseError> {
    let mut found = None;
    let mut index = 0;

    while index < args.len() {
        if args[index] == flag {
            if found.is_some() {
                return Err(CliParseError::new(format!("duplicate `{flag}` option")));
            }
            if index + 1 >= args.len() {
                return Err(CliParseError::new(format!("missing value for `{flag}`")));
            }
            let value = args.remove(index + 1);
            if value.starts_with("--") {
                return Err(CliParseError::new(format!("missing value for `{flag}`")));
            }
            args.remove(index);
            found = Some(value);
        } else if let Some(value) = args[index].strip_prefix(&format!("{flag}=")) {
            if found.is_some() {
                return Err(CliParseError::new(format!("duplicate `{flag}` option")));
            }
            if value.is_empty() {
                return Err(CliParseError::new(format!("missing value for `{flag}`")));
            }
            found = Some(value.to_string());
            args.remove(index);
        } else {
            index += 1;
        }
    }

    Ok(found)
}

fn parse_window(value: &str) -> Result<Window, CliParseError> {
    let Some((start, limit)) = value.split_once(':') else {
        return Err(CliParseError::new(
            "`--window` must use START:LIMIT, for example --window 0:200",
        ));
    };
    Ok(Window {
        start: parse_u32_option("--window START", start)?,
        limit: parse_u32_option("--window LIMIT", limit)?,
    })
}

fn parse_u32_option(flag: &str, value: &str) -> Result<u32, CliParseError> {
    value
        .parse::<u32>()
        .map_err(|_| CliParseError::new(format!("`{flag}` expects a non-negative integer")))
}

#[cfg(test)]
#[path = "args/tests.rs"]
mod tests;
