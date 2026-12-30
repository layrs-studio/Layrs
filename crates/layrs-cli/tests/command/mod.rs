//! What the command tests share: a folder and `layrs --json`.
#![allow(dead_code, unused_imports)]
use serde_json::Value;
use std::{
    path::Path,
    process::{Command, ExitStatus},
};

#[path = "../../../layrs-client-core/tests/temp_dir/mod.rs"]
mod temp_dir;
pub use temp_dir::TempDir;

/// `layrs --json ARGS` in `root`, not started yet.
pub fn layrs(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_layrs"));
    command.current_dir(root).arg("--json").args(args);
    command
}

/// The envelope `command` prints. It must say `success`, and the exit status
/// must be `expected`.
fn answer(
    command: &mut Command,
    success: bool,
    expected: impl Fn(ExitStatus) -> bool,
) -> (Value, ExitStatus) {
    let output = command.output().unwrap();
    assert!(
        expected(output.status),
        "{command:?}: {} {} {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], success);
    (envelope, output.status)
}

/// The envelope `command` prints. It and the exit status must both say
/// `success`.
pub fn envelope(command: &mut Command, success: bool) -> (Value, ExitStatus) {
    answer(command, success, |status| status.success() == success)
}

/// The data of a command that ends on a conflict, which its exit status says.
pub fn conflicted(command: &mut Command) -> Value {
    let on_a_conflict = |status: ExitStatus| status.code() == Some(3);
    answer(command, true, on_a_conflict).0["data"].take()
}

/// The data of a command that succeeds, the error of one that is refused.
pub fn outcome(command: &mut Command, success: bool) -> Value {
    envelope(command, success).0[if success { "data" } else { "error" }].take()
}

pub fn run(root: &Path, args: &[&str], success: bool) -> Value {
    outcome(&mut layrs(root, args), success)
}

pub fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}
