//! The words of a `layrs remote` command as the action they ask for.
use super::*;
use crate::input::absolute_text;
use layrs_client_core::native_scm::{AdministrationCommand, remote::ProjectionHistoricalSelection};
use layrs_core::scm::{LayerId, ObjectId, RepoPath, SpaceId, StepId};

pub(super) fn parse(words: &[&str], options: &Options) -> Result<Action, CliError> {
    for area in [
        project,
        partial,
        policy,
        administration,
        reviews_and_runs,
        history_and_releases,
    ] {
        if let Some(action) = area(words, options)? {
            return Ok(action);
        }
    }
    Err(CliError::usage(
        "usage: layrs remote login | whoami | logout | contexts | projects [--context WORKSPACE_ID] | metrics | storage-budget [SPACE_ID] | provision WORKSPACE_SLUG SPACE_SLUG [--context WORKSPACE_ID] | publish [--integrate] | receive | clone SPACE_ID NEW_OR_EMPTY_DIRECTORY --endpoint HTTPS_URL [--ca FILE]",
    ))
}

fn project(words: &[&str], options: &Options) -> Result<Option<Action>, CliError> {
    Ok(Some(match words {
        ["login"] => Action::StartLogin,
        ["whoami"] => Action::Whoami,
        ["logout"] => Action::Logout,
        ["contexts"] => Action::ListContexts,
        ["projects"] => Action::ListSpaces {
            limit: None,
            cursor: None,
            context_id: options.context.clone(),
        },
        ["provision", workspace, slug] => Action::Provision {
            workspace: (*workspace).into(),
            slug: (*slug).into(),
            context_id: options.context.clone(),
            expected_space: None,
        },
        ["file", step, path] => Action::ReadFile {
            step: StepId::parse(*step).map_err(error)?,
            path: RepoPath::parse(*path).map_err(error)?,
            output: options
                .output
                .as_ref()
                .map(PathBuf::from)
                .ok_or_else(|| CliError::usage("remote file requires --output NEW_FILE"))?,
        },
        ["observe", file] => action_file(file, "observation", "observeStep")?,
        ["publish"] => Action::Publish { integrate: false },
        ["publish", "--integrate"] => Action::Publish { integrate: true },
        ["publish-candidates"] => Action::PublishCandidates,
        ["receive"] => Action::Receive,
        // Named after its folder, as with `git clone`.
        ["clone", space, folder] => Action::Clone {
            space: SpaceId::parse(*space).map_err(error)?,
            name: absolute(folder.as_ref())?
                .file_name()
                .map_or_else(|| (*space).into(), |name| name.to_string_lossy().into()),
        },
        _ => return Ok(None),
    }))
}

fn partial(words: &[&str], options: &Options) -> Result<Option<Action>, CliError> {
    let layer = |id: &str| LayerId::parse(id).map_err(error);
    let sequence = |text: &str| number(text, "invalid capture sequence");
    let generation = |text: &str| number(text, "invalid projection generation");
    Ok(Some(match words {
        ["clone-partial", space, step, _] => {
            let space = SpaceId::parse(*space).map_err(error)?;
            let step = StepId::parse(*step).map_err(error)?;
            match options.selection.clone() {
                Some(selection) => Action::CloneProjectionSelected {
                    space,
                    step,
                    selection,
                },
                None => Action::CloneProjection { space, step },
            }
        }
        ["partial-select" | "partial-hydrate"] => Action::ExpandProjectionSelection {
            expected_generation: generation(options.expected_generation.as_deref().ok_or_else(
                || CliError::usage("provide --expected-generation N from partial status"),
            )?)?,
            selection: options.selection.clone().ok_or_else(|| {
                CliError::usage("provide at least one --include PATH or --include-tree SUBTREE")
            })?,
        },
        ["publish-partial", patch, id] => Action::PublishProjection {
            patch_id: sequence(patch)?,
            layer_id: layer(id)?,
        },
        ["candidate-partial", patch, id] => Action::PublishProjectionCandidate {
            patch_id: sequence(patch)?,
            layer_id: layer(id)?,
        },
        ["receive-partial", id] => Action::ReceiveProjection {
            layer_id: layer(id)?,
        },
        ["migrate-partial", id, destination] => Action::MigrateProjection {
            layer_id: layer(id)?,
            destination: absolute_text(destination.as_ref())?,
        },
        ["partial-historical-preview", patch, id, step, paths] => {
            Action::PreviewProjectionHistoricalRestore {
                patch_id: sequence(patch)?,
                layer_id: layer(id)?,
                selection: ProjectionHistoricalSelection {
                    step_id: StepId::parse(*step).map_err(error)?,
                    paths: serde_json::from_value(json_file(paths)?).map_err(error)?,
                },
            }
        }
        ["partial-rebase-preview", patch, id] => Action::PreviewProjectionRebase {
            patch_id: sequence(patch)?,
            layer_id: layer(id)?,
        },
        ["partial-rebase-apply", preview, choices] => Action::ApplyProjectionRebase {
            preview: Box::new(serde_json::from_value(json_file(preview)?).map_err(error)?),
            choices: serde_json::from_value(json_file(choices)?).map_err(error)?,
        },
        ["partial-directory-preview", from, source, destination] => {
            Action::PreviewProjectionDirectoryMove {
                expected_generation: generation(from)?,
                source: RepoPath::parse(*source).map_err(error)?,
                destination: RepoPath::parse(*destination).map_err(error)?,
            }
        }
        ["partial-directory-apply", file] => apply(
            "applyProjectionDirectoryMove",
            &json_file(file)?,
            &["/data"],
        )?,
        ["partial-restore-preview", file] => {
            action_file(file, "restore", "previewProjectionRestore")?
        }
        ["partial-restore-apply", file] => {
            apply("applyProjectionRestore", &json_file(file)?, &["/data"])?
        }
        _ => return Ok(None),
    }))
}

fn policy(words: &[&str], _: &Options) -> Result<Option<Action>, CliError> {
    Ok(Some(match words {
        ["choose-preview", file] => action_file(file, "choose", "previewChoose")?,
        ["choose-apply", file] => apply("applyChoose", &json_file(file)?, NAMED_PREVIEW)?,
        ["policy-apply", file] => apply("applyPolicy", &json_file(file)?, NAMED_PREVIEW)?,
        ["policy-preview", id] => Action::PreviewPolicy {
            policy_set_id: ObjectId::parse(*id).map_err(error)?,
        },
        ["policy-preview-rules", file] => Action::PreviewPolicyRules {
            rules: json_file(file)?,
        },
        ["policy-read"] => Action::ReadPolicyRules {},
        ["policy-replace", policy, file] => Action::PreviewReplacePolicyRules {
            policy_id: serde_json::from_value(json!(policy)).map_err(error)?,
            rules: json_file(file)?,
        },
        _ => return Ok(None),
    }))
}

fn administration(words: &[&str], _: &Options) -> Result<Option<Action>, CliError> {
    let after = |text: Option<&&str>| {
        text.map_or(Ok(0), |text| {
            number(text, "invitation cursor must be a non-negative integer")
        })
    };
    let position = |text: &str, refusal| number::<u32>(text, refusal);
    let from_json = |command| serde_json::from_value(command).map_err(error);
    let command = match words {
        ["teams"] => from_json(json!({"action":"listTeams"}))?,
        ["policy-management"] => from_json(json!({"action":"policyManagement"}))?,
        ["team-members"] => from_json(json!({"action":"eligibleTeamMembers"}))?,
        ["team-create", file] => {
            from_json(json!({"action":"createTeam","request":json_file(file)?}))?
        }
        ["team-update", team, file] => {
            from_json(json!({"action":"updateTeam","team":team,"request":json_file(file)?}))?
        }
        ["team-archive", team, file] => {
            from_json(json!({"action":"archiveTeam","team":team,"request":json_file(file)?}))?
        }
        ["team-history", team] => from_json(
            json!({"action":"teamHistory","team":team,"after":0,"limit":20,"anchor":null}),
        )?,
        ["team-history", team, after, anchor] => from_json(json!({
            "action": "teamHistory",
            "team": team,
            "after": position(after, "invalid history position")?,
            "limit": 20,
            "anchor": position(anchor, "invalid history anchor")?,
        }))?,
        ["metrics"] => AdministrationCommand::Metrics {},
        ["storage-budget"] => AdministrationCommand::StorageBudget { space: None },
        ["storage-budget", space] => AdministrationCommand::StorageBudget {
            space: Some(SpaceId::parse(*space).map_err(error)?),
        },
        ["invitations-inbox", cursor @ ..] if cursor.len() < 2 => {
            AdministrationCommand::InvitationInbox {
                after: after(cursor.first())?,
            }
        }
        ["invitations", cursor @ ..] if cursor.len() < 2 => {
            AdministrationCommand::ListInvitations {
                after: after(cursor.first())?,
            }
        }
        ["invite-member", file] => AdministrationCommand::InviteMember {
            request: json_file(file)?,
        },
        ["invitation-decision", invitation, decision] => AdministrationCommand::DecideInvitation {
            invitation: (*invitation).into(),
            decision: (*decision).into(),
        },
        _ => return Ok(None),
    };
    Ok(Some(Action::Administration { command }))
}

fn reviews_and_runs(words: &[&str], _: &Options) -> Result<Option<Action>, CliError> {
    let command = match words {
        ["scoped-review", file] => {
            let request = json!({"action":"scopedReview","command":json_file(file)?});
            return serde_json::from_value(request).map_err(error);
        }
        ["reviews", cursor @ ..] if cursor.len() < 2 => {
            json!({"action":"listReviewsPage","cursor":cursor.first(),"limit":50})
        }
        ["review", review] => json!({"action":"review","review":review}),
        ["review-propose", file] => {
            json!({"action":"propose","review":null,"request":json_file(file)?})
        }
        ["review-update", review, file] => {
            json!({"action":"propose","review":review,"request":json_file(file)?})
        }
        ["review-action", review, file] => {
            json!({"action":"decide","review":review,"request":json_file(file)?})
        }
        ["review-correct", review, comment, file] => {
            json!({"action":"correctComment","review":review,"comment":comment,"request":json_file(file)?})
        }
        ["runs", cursor @ ..] if cursor.len() < 2 => {
            json!({"action":"listRunsPage","cursor":cursor.first(),"limit":50})
        }
        ["run", run] => json!({"action":"runDetail","run":run}),
        ["run-cancel", run, file] => {
            json!({"action":"cancelRun","run":run,"request":json_file(file)?})
        }
        _ => return Ok(None),
    };
    collaboration(command)
}

fn history_and_releases(words: &[&str], options: &Options) -> Result<Option<Action>, CliError> {
    let command = match words {
        ["history", anchor, cursor @ ..] if cursor.len() < 2 => {
            let filter =
                json!({"actorId":options.actor,"since":options.since,"until":options.until});
            json!({"action":"stepHistory","anchor":anchor,"cursor":cursor.first(),"limit":30,"path":options.path,"filter":filter})
        }
        ["compare", before, after] => json!({"action":"compare","before":before,"after":after}),
        ["releases"] => json!({"action":"listReleases"}),
        ["release-events", release] => json!({"action":"releasePublications","release":release}),
        ["release-publish", release] if options.reason.is_none() => {
            json!({"action":"publishRelease","release":release,"request":publication_request(options)?})
        }
        ["release-revoke", release, publication] => {
            let mut request = publication_request(options)?;
            request["reason"] = json!(
                options
                    .reason
                    .as_ref()
                    .ok_or_else(|| CliError::usage("release-revoke requires --reason TEXT"))?
            );
            json!({"action":"revokeRelease","release":release,"publication":publication,"request":request})
        }
        _ => return Ok(None),
    };
    collaboration(command)
}

fn collaboration(command: Value) -> Result<Option<Action>, CliError> {
    let command = serde_json::from_value(command).map_err(error)?;
    Ok(Some(Action::Collaboration { command }))
}

fn publication_request(options: &Options) -> Result<Value, CliError> {
    let request = options.request_id.as_ref().ok_or_else(|| {
        CliError::usage("provide --request-id UNIQUE_ID; reuse it for the same retry")
    })?;
    let last = options.expected_last.as_ref().ok_or_else(|| {
        CliError::usage("provide --expected-last EVENT_OBJECT_ID or none from release-events")
    })?;
    let last = Some(last).filter(|last| *last != "none");
    Ok(json!({"requestId":request,"expectedLastEventId":last}))
}

/// Where a command's answer holds a preview: under its name in `--json`, or in
/// the file of `--output`.
const NAMED_PREVIEW: &[&str] = &["/data/preview", "/preview"];

/// `action` on the preview of a request file, found at the first of `places`,
/// else the whole file.
fn apply(action: &str, document: &Value, places: &[&str]) -> Result<Action, CliError> {
    let preview = places
        .iter()
        .find_map(|place| document.pointer(place))
        .unwrap_or(document);
    serde_json::from_value(json!({"action":action,"preview":preview})).map_err(error)
}

fn number<T: std::str::FromStr>(text: &str, refusal: &str) -> Result<T, CliError> {
    text.parse().map_err(|_| CliError::usage(refusal))
}

fn json_file(path: &str) -> Result<serde_json::Value, CliError> {
    let bytes = read_bounded(path, 256 * 1024, "request file exceeds 256 KiB")?;
    serde_json::from_slice(&bytes).map_err(error)
}
/// `action` with the fields of a `kind` request, which never names its action.
fn action_file(path: &str, kind: &str, action: &str) -> Result<Action, CliError> {
    let mut request = json_file(path)?;
    let fields = request
        .as_object_mut()
        .ok_or_else(|| CliError::usage(format!("{kind} request must be a JSON object")))?;
    if fields.contains_key("action") {
        return Err(CliError::usage(format!(
            "{kind} request must not supply an action"
        )));
    }
    fields.insert("action".into(), action.into());
    serde_json::from_value(request).map_err(error)
}
