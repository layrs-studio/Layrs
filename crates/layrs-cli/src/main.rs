use layrs_cli::args::{Cli, CliCommand, parse_args, usage};
use layrs_cli::error::{CliError, ExitCode};
use layrs_cli::render::{self, Rendered};
use layrs_client_core::native_scm::{
    MAINTENANCE_COMMAND, run_detached_maintenance, start_due_maintenance,
};
use std::io::{ErrorKind, Write};

fn main() {
    layrs_store_local::reserve_descriptors();
    let raw_args = std::env::args().skip(1).collect::<Vec<_>>();
    // Detached deletion of a dropped Room's folder (spawned by `room drop`).
    if raw_args.first().map(String::as_str) == Some(layrs_cli::native_room::PURGE_COMMAND) {
        std::process::exit(layrs_cli::native_room::purge_dropped(&raw_args[1..]));
    }
    // Detached maintenance pass (started after a batch found one due).
    if raw_args.first().map(String::as_str) == Some(MAINTENANCE_COMMAND) {
        std::process::exit(run_detached_maintenance(&raw_args[1..]));
    }
    #[cfg(windows)]
    if raw_args.first().map(String::as_str) == Some(layrs_cli::native_room::PURGE_VIRTUAL_COMMAND) {
        std::process::exit(layrs_cli::native_room::purge_dropped_virtual(
            &raw_args[1..],
        ));
    }
    let wants_json = raw_args.iter().any(|arg| arg == "--json");

    let cli = match parse_args(raw_args) {
        Ok(cli) => cli,
        Err(error) => {
            if wants_json {
                say(&render::error_json(error.message()));
            } else {
                eprintln!("{error}");
                eprintln!("{}", usage());
            }
            std::process::exit(ExitCode::Usage.as_i32());
        }
    };

    if let Some(exit_code) = layrs_cli::native_vfs::run_foreground(&cli) {
        std::process::exit(exit_code.as_i32());
    }
    let json = cli.globals.json;
    let run_span = layrs_store_local::perf::span("cli.run");
    let result = run(&cli);
    drop(run_span);
    let code = match result {
        Ok(rendered) => {
            let exit_code = exit_code(&cli.command, &rendered.data);
            if json {
                say(&render::ok_json(rendered.data));
            } else {
                say(&rendered.human);
            }
            exit_code.as_i32()
        }
        Err(error) => {
            if json {
                say(&render::error_json(&error.message));
            } else {
                eprintln!("{error}");
            }
            error.exit_code.as_i32()
        }
    };
    // Once the output is written; a command may also fail after committing
    // a batch.
    start_due_maintenance();
    // Opt-in diagnostics (LAYRS_PERF=1) go to stderr, never into the JSON envelope.
    layrs_store_local::perf::emit(&std::env::args().skip(1).collect::<Vec<_>>().join(" "));
    std::process::exit(code);
}

/// Prints an answer. A reader that stops early, as `head` does, is no failure.
fn say(answer: &str) {
    match writeln!(std::io::stdout(), "{answer}") {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => {
            eprintln!("The answer could not be written: {error}");
            std::process::exit(ExitCode::Runtime.as_i32());
        }
        _ => {}
    }
}

/// How a command ends that did what it was asked, and answers `data`.
fn exit_code(command: &CliCommand, data: &serde_json::Value) -> ExitCode {
    let conflicts = match command {
        CliCommand::Doctor if data["clean"] != true || data["complete"] != true => {
            return ExitCode::Runtime;
        }
        CliCommand::Weave(_) => data["conflicts"].as_array().map_or(0, Vec::len) as u64,
        CliCommand::Rewrite { preview, .. } => {
            let made = if *preview { "preview" } else { "rewrite" };
            data[made]["conflictCount"].as_u64().unwrap_or(0)
        }
        _ => 0,
    };
    if conflicts > 0 {
        ExitCode::Conflict
    } else {
        ExitCode::Success
    }
}

fn run(cli: &Cli) -> Result<Rendered, CliError> {
    if cli.command == CliCommand::Help {
        return Ok(Rendered {
            human: usage().to_string(),
            data: serde_json::json!({ "usage": usage() }),
        });
    }
    layrs_cli::native::try_run(cli).unwrap_or_else(|| {
        Err(CliError::runtime(
            "No Layrs project found here. Run `layrs init NAME` to create one.",
        ))
    })
}
