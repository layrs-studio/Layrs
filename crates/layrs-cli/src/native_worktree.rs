use crate::{
    args::{Cli, WorktreeCommand},
    error::{CliError, error},
    input::absolute_text,
    render::Rendered,
};
use layrs_client_core::native_scm::{NativeWorkspace, WorkspaceAction, execute_workspace};
use std::path::Path;

pub(super) fn run(cli: &Cli, root: &Path, command: &WorktreeCommand) -> Result<Rendered, CliError> {
    let action = match command {
        WorktreeCommand::List => WorkspaceAction::ListWorktrees,
        WorktreeCommand::Create { path, layer, step } => WorkspaceAction::CreateWorktree {
            path: absolute_text(path)?,
            layer: layer.clone(),
            step: step.clone(),
        },
        WorktreeCommand::Open { path } => WorkspaceAction::OpenWorktree {
            path: absolute_text(path)?,
        },
        WorktreeCommand::Resume => WorkspaceAction::ResumeWorktreeCreation,
    };
    let source = if matches!(command, WorktreeCommand::Resume) {
        // An interrupted creation may not yet be registered, so discovery
        // cannot open it. The static resume API validates the durable intent.
        let mut selected = root.to_path_buf();
        'ancestors: for directory in root.ancestors() {
            for marker in [".layrs", ".layrs.reservation"] {
                match std::fs::symlink_metadata(directory.join(marker)) {
                    Ok(_) => {
                        selected = directory.to_path_buf();
                        break 'ancestors;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(error(e)),
                }
            }
        }
        selected
    } else if matches!(command, WorktreeCommand::Open { .. }) {
        root.to_path_buf()
    } else {
        NativeWorkspace::discover(cli.start(root))
            .and_then(|workspace| workspace.checkout_root())
            .map_err(error)?
    };
    let data = execute_workspace(source, action).map_err(error)?;
    let human = if matches!(command, WorktreeCommand::List) {
        data["worktrees"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|worktree| {
                format!(
                    "{}  {}",
                    worktree["worktreeId"].as_str().unwrap_or(""),
                    worktree["checkoutRoot"].as_str().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        format!(
            "Worktree {} at {}",
            data["worktreeId"].as_str().unwrap_or(""),
            data["path"].as_str().unwrap_or("")
        )
    };
    Ok(Rendered { human, data })
}
