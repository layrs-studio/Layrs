use crate::{
    args::Cli,
    error::{CliError, error},
    input::{absolute, read_bounded},
    render::{Rendered, divergent},
};
use layrs_client_core::native_scm::{
    NativeRemoteAction as Action, NativeRemoteRequest, execute_remote,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
#[path = "native_remote_actions.rs"]
mod actions;
#[path = "native_selection.rs"]
mod selection;

pub fn run(cli: &Cli, arguments: &[String]) -> Result<Rendered, CliError> {
    execute(prepare(cli, arguments)?)
}

struct PreparedRequest {
    root: PathBuf,
    origin: String,
    ca_pem: Option<String>,
    action: Action,
    /// Where `--output` writes a preview or a downloaded file.
    output: Option<String>,
}

/// The options some of the commands read.
struct Options {
    selection: Option<layrs_core::projection::ProjectionSelection>,
    expected_generation: Option<String>,
    request_id: Option<String>,
    context: Option<String>,
    output: Option<String>,
    path: Option<String>,
    actor: Option<String>,
    since: Option<String>,
    until: Option<String>,
    expected_last: Option<String>,
    reason: Option<String>,
}

fn prepare(cli: &Cli, arguments: &[String]) -> Result<PreparedRequest, CliError> {
    let mut args = arguments.to_vec();
    let offline = is_one_of(
        &args,
        &[
            "partial-observe",
            "partial-prepare",
            "partial-resume-preparation",
        ],
    );
    let selection = selection::take(&mut args)?;
    let expected_generation = option(&mut args, "--expected-generation")?;
    if !offline {
        only_for(
            &args,
            expected_generation.is_some(),
            &["partial-select", "partial-hydrate"],
            "--expected-generation requires remote partial-select or partial-hydrate",
        )?;
    }
    let origin = option(&mut args, "--endpoint")?
        .or_else(|| std::env::var("LAYRS_SERVER_ENDPOINT").ok())
        .ok_or_else(|| {
            CliError::usage("remote requires --endpoint HTTPS_URL or LAYRS_SERVER_ENDPOINT")
        })?;
    let ca_pem = option(&mut args, "--ca")?
        .map(|path| {
            let pem = read_bounded(path, 1024 * 1024, "CA exceeds 1 MiB")?;
            String::from_utf8(pem).map_err(error)
        })
        .transpose()?;
    let mut root = cli.root()?;
    if offline {
        let (root, action) =
            crate::native_offline::remote_action(&root, args, expected_generation)?;
        return Ok(PreparedRequest {
            root,
            origin,
            ca_pem,
            action,
            output: None,
        });
    }
    let options = take_options(&mut args, selection, expected_generation)?;
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    if let ["clone", _, path] | ["clone-partial", _, _, path] = words.as_slice() {
        root = absolute(path.as_ref())?;
    }
    Ok(PreparedRequest {
        root,
        origin,
        ca_pem,
        action: actions::parse(&words, &options)?,
        output: options.output,
    })
}

/// Takes the options out of `args`, each one only from a command that reads it.
fn take_options(
    args: &mut Vec<String>,
    selection: Option<layrs_core::projection::ProjectionSelection>,
    expected_generation: Option<String>,
) -> Result<Options, CliError> {
    let request_id = option(args, "--request-id")?;
    let context = option(args, "--context")?;
    only_for(
        args,
        context.is_some(),
        &["provision", "projects"],
        "--context requires remote provision or projects",
    )?;
    let output = option(args, "--output")?;
    let path = option(args, "--path")?;
    let actor = option(args, "--actor")?;
    let since = option(args, "--since")?;
    let until = option(args, "--until")?;
    only_for(
        args,
        path.is_some() || actor.is_some() || since.is_some() || until.is_some(),
        &["history"],
        "--path/--actor/--since/--until are only supported by remote history",
    )?;
    only_for(
        args,
        output.is_some(),
        &[
            "choose-preview",
            "policy-preview",
            "policy-preview-rules",
            "policy-replace",
            "partial-restore-preview",
            "partial-directory-preview",
            "partial-rebase-preview",
            "partial-historical-preview",
            "file",
        ],
        "--output requires a policy/choose preview or file download",
    )?;
    let expected_last = option(args, "--expected-last")?;
    let reason = option(args, "--reason")?;
    only_for(
        args,
        request_id.is_some() || expected_last.is_some() || reason.is_some(),
        &["release-publish", "release-revoke"],
        "release mutation options require release-publish or release-revoke",
    )?;
    Ok(Options {
        selection,
        expected_generation,
        request_id,
        context,
        output,
        path,
        actor,
        since,
        until,
        expected_last,
        reason,
    })
}

fn is_one_of(args: &[String], commands: &[&str]) -> bool {
    args.first()
        .is_some_and(|command| commands.contains(&command.as_str()))
}

/// Refuses an option that was `given` to another command than `commands`.
fn only_for(
    args: &[String],
    given: bool,
    commands: &[&str],
    refusal: &str,
) -> Result<(), CliError> {
    if given && !is_one_of(args, commands) {
        return Err(CliError::usage(refusal));
    }
    Ok(())
}

fn execute(prepared: PreparedRequest) -> Result<Rendered, CliError> {
    let PreparedRequest {
        root,
        origin,
        ca_pem,
        action,
        output,
    } = prepared;
    let login = matches!(action, Action::StartLogin);
    let partial_publication = matches!(
        action,
        Action::PublishProjection { .. } | Action::PublishProjectionCandidate { .. }
    );
    let refusal = refusal(&action);
    // Where the answer holds the preview `--output` keeps. A download wrote its
    // own file.
    let preview = match action {
        Action::ReadFile { .. } => None,
        Action::PreviewProjectionRestore { .. } | Action::PreviewProjectionDirectoryMove { .. } => {
            Some("")
        }
        _ => Some("/preview"),
    };
    let request = |action| NativeRemoteRequest {
        origin: origin.clone(),
        ca_pem: ca_pem.clone(),
        expected_principal_id: None,
        action,
    };
    let clones = matches!(
        action,
        Action::Clone { .. }
            | Action::CloneProjection { .. }
            | Action::CloneProjectionSelected { .. }
    );
    let made = clones && !root.exists();
    if made {
        std::fs::create_dir_all(&root).map_err(error)?;
    }
    let answer = crate::native_interrupt::run_remote(&root, request(action));
    if made && answer.is_err() {
        // Only if nothing was written there.
        let _ = std::fs::remove_dir(&root);
    }
    let mut data = answer.map_err(error)?;
    if partial_publication {
        return present_partial_publication(data);
    }
    let receipt = &data["receipt"];
    if let Some(refusal) = refusal.filter(|_| receipt["status"] != "applied") {
        return Err(CliError::runtime(format!("{refusal}{}", reasons(receipt))));
    }
    if let Some((path, preview)) = output.zip(preview) {
        write_preview(&path, data.pointer(preview).unwrap_or(&Value::Null))?;
    }
    if login {
        data = wait_for_login(data, || {
            execute_remote(&root, request(Action::PollLogin)).map_err(error)
        })?;
    }
    Ok(Rendered {
        human: human_answer(&data)?,
        data,
    })
}

/// What to say when the server did not apply a mutation.
fn refusal(action: &Action) -> Option<&'static str> {
    match action {
        Action::Publish { integrate: false } => Some(
            "Remote publication was refused. Receive first, or keep both sides with `--integrate`; then check permissions and gates.",
        ),
        Action::Publish { .. } | Action::PublishCandidates => {
            Some("Remote publication was refused. Receive first; then check permissions and gates.")
        }
        Action::ApplyChoose { .. } => Some(
            "Remote choose was refused. Check permissions and gates; recreate the preview if the remote View changed.",
        ),
        Action::ApplyPolicy { .. } => Some(
            "Policy change refused. Check current authority and recreate the preview if its expectations changed.",
        ),
        Action::ObserveStep { .. } => {
            Some("Observation refused. Check the admitted Step, permissions and idempotency key.")
        }
        _ => None,
    }
}

/// Why the server refused, a line each. Its words are quoted, and so escaped.
fn reasons(receipt: &Value) -> String {
    let rejections = receipt["rejections"].as_array().into_iter().flatten();
    let reason = |rejection: &Value| {
        let code = rejection["code"].as_str().unwrap_or("");
        format!("\n{code}: {}", rejection["message"])
    };
    rejections.map(reason).collect()
}

/// A preview as the request file its `apply` command reads.
fn write_preview(path: &str, preview: &Value) -> Result<(), CliError> {
    use std::io::Write;
    let bytes = serde_json::to_vec_pretty(preview).map_err(error)?;
    if bytes.len() > 256 * 1024 {
        return Err(CliError::usage(
            "preview exceeds the 256 KiB request file limit",
        ));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(error)?;
    file.write_all(&bytes).map_err(error)?;
    file.sync_all().map_err(error)
}

/// Shows the code to approve, then polls until the login is decided.
fn wait_for_login(
    mut data: Value,
    poll: impl Fn() -> Result<Value, CliError>,
) -> Result<Value, CliError> {
    eprintln!(
        "Open {} and approve code {}",
        data["verificationUri"].as_str().unwrap_or(""),
        data["userCode"].as_str().unwrap_or("")
    );
    let until =
        Instant::now() + Duration::from_secs(data["expiresIn"].as_u64().unwrap_or(600).min(900));
    while data["status"] == "pending" {
        if Instant::now() >= until {
            return Err(CliError::runtime(
                "Device login expired; run remote login again.",
            ));
        }
        std::thread::sleep(Duration::from_secs(
            data["interval"].as_u64().unwrap_or(5).clamp(1, 30),
        ));
        data = poll()?;
    }
    Ok(data)
}

fn human_answer(data: &Value) -> Result<String, CliError> {
    let layers = data.pointer("/received/divergentLayers");
    if let Some(joins) = layers.and_then(divergent) {
        return Ok(format!(
            "Received. Both sides moved: join the heads, then publish.\n{joins}"
        ));
    }
    if data["conflicted"] == true {
        return Ok(if data["status"] == "cloned" {
            "cloned\nIts conflicts are not resolved, and the folder is empty until they are: see `layrs weave conflicts` there"
        } else {
            "Received. The Layer has conflicts, and the folder keeps its files until they are resolved: see `layrs weave conflicts`"
        }
        .into());
    }
    let Some(status) = data["status"].as_str() else {
        return serde_json::to_string_pretty(data).map_err(error);
    };
    // A sign-in says where the token went, and so whether it is encrypted.
    Ok(match data["credentialStore"]["message"].as_str() {
        Some(place) => format!("{status}\n{place}"),
        None => status.into(),
    })
}

fn present_partial_publication(data: Value) -> Result<Rendered, CliError> {
    let receipt = &data["receipt"]["receipt"];
    let status = receipt["status"].as_str();
    if data["historical"] == true {
        if data["pendingLocalAcceptance"] != false
            || !matches!(status, Some("applied" | "rejected"))
        {
            return Err(CliError::runtime(
                "Historical publication response is not a completed terminal receipt.",
            ));
        }
        // Replaying a terminal historical receipt is a successful local result,
        // including a rejection. Preserve all original correlation and evidence.
        let human = format!(
            "Completed historical publication receipt: {}.\nOriginal client: {}; principal: {}; Space: {}.\nNo new publication was attempted.",
            status.unwrap(),
            receipt["clientId"].as_str().unwrap_or("unknown"),
            receipt["principalId"].as_str().unwrap_or("unknown"),
            receipt["spaceId"].as_str().unwrap_or("unknown"),
        );
        return Ok(Rendered { human, data });
    }
    if status != Some("applied") {
        return Err(CliError::runtime(format!(
            "Partial publication refused; the durable receipt is retained. Receive current state and verify permissions before preparing another capture.{}",
            reasons(receipt)
        )));
    }
    if data["pendingLocalAcceptance"] == true {
        return Err(CliError::runtime(
            "Partial publication committed remotely; local acceptance is pending. Retry the same capture sequence to finish it.",
        ));
    }
    Ok(Rendered {
        human: serde_json::to_string_pretty(&data).map_err(error)?,
        data,
    })
}
fn option(args: &mut Vec<String>, name: &str) -> Result<Option<String>, CliError> {
    let Some(at) = args.iter().position(|a| a == name) else {
        return Ok(None);
    };
    if at + 1 >= args.len() || args[at + 1].starts_with("--") {
        return Err(CliError::usage(format!("{name} needs a value")));
    }
    args.remove(at);
    let value = args.remove(at);
    if args.iter().any(|a| a == name) {
        return Err(CliError::usage(format!("duplicate {name}")));
    }
    Ok(Some(value))
}

#[cfg(test)]
#[path = "native_remote_tests.rs"]
mod tests;
