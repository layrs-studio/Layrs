//! Automatic maintenance of a Store: started detached by the program whose
//! batch found a pass due, and run by that same executable.
use super::warm_step_projections;
use layrs_store_local::scm_v1::{
    maintain, maintain_explicit, maintenance_paused, maintenance_running, rewrite_metadata,
    take_maintenance_due, trim_projections, MaintenanceOutcome, ProjectionTrim,
};
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// First argument of the detached process: a program that calls
/// [`start_due_maintenance`] runs [`run_detached_maintenance`] with the
/// arguments that follow it, before anything else.
pub const MAINTENANCE_COMMAND: &str = "__layrs-maintenance";

/// The most passes one maintenance run makes: each consolidates one group.
const MAX_PASSES: usize = 8;

/// What maintenance passes did together: every pack file they consolidated, or
/// why there was none, and the failure that ended them after some did.
pub struct MaintenancePasses {
    pub outcome: MaintenanceOutcome,
    pub failure: Option<String>,
}
impl MaintenancePasses {
    /// Whether they retired pack files, which cached projections may name.
    pub fn consolidated(&self) -> bool {
        matches!(self.outcome, MaintenanceOutcome::Consolidated { .. })
    }
}

/// Passes over the Store at `store_root` while they consolidate (or a
/// candidate moved meanwhile), at most `MAX_PASSES`; `explicit` ones first
/// consolidate every pack into one while their decompressed total stays small
/// (`maintain_explicit`).
pub fn run_maintenance_passes(
    store_root: &Path,
    explicit: bool,
) -> Result<MaintenancePasses, String> {
    let mut consolidated = 0;
    let mut last = MaintenanceOutcome::NothingToDo;
    let mut failure = None;
    for _ in 0..MAX_PASSES {
        let pass = if explicit {
            maintain_explicit(store_root)
        } else {
            maintain(store_root)
        };
        match pass {
            Ok(MaintenanceOutcome::Consolidated { packs }) => consolidated += packs,
            Ok(outcome) => {
                last = outcome;
                if !matches!(outcome, MaintenanceOutcome::Abandoned) {
                    break;
                }
            }
            // What earlier passes consolidated stays done; the failure is
            // recorded by the Store and reported.
            Err(error) if consolidated > 0 => {
                failure = Some(error);
                break;
            }
            Err(error) => return Err(error),
        }
    }
    let outcome = match consolidated {
        0 => last,
        packs => MaintenanceOutcome::Consolidated { packs },
    };
    Ok(MaintenancePasses { outcome, failure })
}

/// Starts, detached, a maintenance run on each Store a batch of this process
/// found one due on, as git starts its automatic maintenance: unless
/// `LAYRS_AUTO_MAINTENANCE=0` or a pass is running there. Best effort: a
/// failure to start changes nothing (the next batch notes it due again).
pub fn start_due_maintenance() {
    let roots = take_maintenance_due();
    if roots.is_empty()
        || std::env::var_os("LAYRS_AUTO_MAINTENANCE").is_some_and(|value| value == "0")
    {
        return;
    }
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    for root in roots {
        if maintenance_running(&root) || maintenance_paused(&root) {
            continue;
        }
        if let Ok(mut child) = spawn_detached(&executable, &root) {
            layrs_store_local::perf::count("client.maintenance_started", 1);
            // Desktop outlives the run, which would stay a zombie until then.
            let _ = std::thread::Builder::new().spawn(move || child.wait());
        }
    }
}

fn spawn_detached(executable: &Path, root: &Path) -> std::io::Result<Child> {
    let mut command = Command::new(executable);
    // Its own working directory: it holds no checkout folder open.
    command
        .arg(MAINTENANCE_COMMAND)
        .arg(root)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    layrs_store_local::keep_standard_handles_private();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: outlives this console.
        const FLAGS: u32 = 0x0800_0000 | 0x0000_0200;
        // CREATE_BREAKAWAY_FROM_JOB too: a kill-on-close job (a CI runner, an
        // IDE task) would end the pass with its command. Refused unless the
        // job allows it, then retried without.
        command.creation_flags(FLAGS | 0x0100_0000);
        command.spawn().or_else(|_| {
            command.creation_flags(FLAGS);
            command.spawn()
        })
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0).spawn()
    }
}

/// The detached maintenance run on the Store at `args[0]`: 0, else 1 when it
/// failed (2 for bad arguments).
pub fn run_detached_maintenance(args: &[String]) -> i32 {
    let [root] = args else {
        return 2;
    };
    let root = Path::new(root);
    let passes = run_maintenance_passes(root, false);
    let consolidated = passes.as_ref().is_ok_and(MaintenancePasses::consolidated);
    let code = match passes {
        Ok(MaintenancePasses { failure: None, .. }) => 0,
        Ok(_) | Err(_) => 1,
    };
    // Then the projection cache trim and the metadata rewrite, bounded for
    // automatic runs; their failures do not change the code (the rewrite's is
    // recorded by the Store). The kept projections are read again only once a
    // pass retired packs they may name files in.
    if let Ok(ProjectionTrim::Trimmed { bases, .. }) = trim_projections(root) {
        if consolidated {
            warm_step_projections(root, &bases);
        }
    }
    let _ = rewrite_metadata(root, true);
    // Opt-in diagnostics (`LAYRS_PERF_OUT` for a process without stderr).
    layrs_store_local::perf::emit(MAINTENANCE_COMMAND);
    code
}
