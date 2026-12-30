//! Explicit administration routes. Secrets have no Debug implementation and
//! flow only to the requesting interface, never the OS session credential slot.
use super::remote::{is_digest, is_plain, RemoteResult};
use super::{NativeRemote, NativeRemoteError};
use layrs_core::scm::{LayerId, SpaceId};
use layrs_sync::v3::PrincipalId;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeTeamRole {
    Member,
    Auditor,
    ReleaseManager,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeTeamRequest {
    pub idempotency_key: String,
    pub expected_version: u32,
    pub name: String,
    pub role: NativeTeamRole,
    pub member_principal_ids: Vec<PrincipalId>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeArchiveTeamRequest {
    pub idempotency_key: String,
    pub expected_version: u32,
    pub reason: String,
}
#[derive(Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AdministrationCommand {
    OrganisationSettings,
    ConfigureOrganisations {
        request: Value,
    },
    ListLenses,
    RetireLens {
        pin: layrs_lens_sdk::LensPin,
    },
    RevokeLens {
        pin: layrs_lens_sdk::LensPin,
    },
    LensCatalog,
    InstallLens {
        request: Value,
    },
    ProjectLenses,
    FilePreview {
        request: Value,
    },
    ConfigureLenses {
        request: Value,
    },
    LensPacket {
        pin: layrs_lens_sdk::LensPin,
    },
    ListTeams {},
    ListOrganisationTeams,
    CreateOrganisationTeam {
        request: Value,
    },
    UpdateOrganisationTeam {
        team: String,
        request: Value,
    },
    ArchiveOrganisationTeam {
        team: String,
        request: Value,
    },
    AssignOrganisationTeam {
        team: String,
        request: Value,
    },
    PolicyManagement {},
    EligibleTeamMembers {},
    TeamHistory {
        team: String,
        after: u32,
        limit: u16,
        anchor: Option<u32>,
    },
    CreateTeam {
        request: NativeTeamRequest,
    },
    UpdateTeam {
        team: String,
        request: NativeTeamRequest,
    },
    ArchiveTeam {
        team: String,
        request: NativeArchiveTeamRequest,
    },
    Metrics {},
    InvitationInbox {
        after: u64,
    },
    ListInvitations {
        after: u64,
    },
    InviteMember {
        request: Value,
    },
    DecideInvitation {
        invitation: String,
        decision: String,
    },
    StorageBudget {
        space: Option<SpaceId>,
    },
    ListAccounts,
    CreateAccount {
        request: Value,
    },
    RevokeAccount {
        principal_id: PrincipalId,
    },
    CreateService {
        request: Value,
    },
    RotateService {
        request: Value,
    },
    ListTokens,
    RevokeToken {
        token_id: String,
    },
    GrantMember {
        request: Value,
    },
    Protection {
        layer: LayerId,
    },
    ConfigureProtection {
        layer: LayerId,
        request: Value,
    },
    ListWebhooks,
    CreateWebhook {
        request: Value,
    },
    WebhookDeliveries {
        webhook: String,
    },
    RotateWebhook {
        webhook: String,
    },
    DisableWebhook {
        webhook: String,
    },
    ReplayWebhook {
        webhook: String,
        delivery_id: String,
    },
    Notifications {
        after: u64,
    },
    MarkNotificationsRead {
        last_sequence: u64,
    },
}
impl AdministrationCommand {
    pub(super) fn needs_space(&self) -> bool {
        !matches!(
            self,
            Self::ListAccounts
                | Self::ListLenses
                | Self::RetireLens { .. }
                | Self::RevokeLens { .. }
                | Self::LensCatalog
                | Self::InstallLens { .. }
                | Self::OrganisationSettings
                | Self::ConfigureOrganisations { .. }
                | Self::Metrics { .. }
                | Self::InvitationInbox { .. }
                | Self::DecideInvitation { .. }
                | Self::StorageBudget { .. }
                | Self::CreateAccount { .. }
                | Self::RevokeAccount { .. }
                | Self::CreateService { .. }
                | Self::RotateService { .. }
                | Self::ListTokens
                | Self::RevokeToken { .. }
        )
    }
}

impl NativeRemote {
    pub(super) fn administer(
        &self,
        space: Option<&SpaceId>,
        command: AdministrationCommand,
    ) -> RemoteResult<Value> {
        let base = match space {
            Some(space) => format!("v3/spaces/{space}"),
            None if command.needs_space() => {
                return Err(invalid("space required for administration"));
            }
            None => String::new(),
        };
        let (method, path, body) = route(&base, command)?;
        if body
            .as_ref()
            .is_some_and(|body| body.to_string().len() > 1024 * 1024)
        {
            return Err(invalid("administration request too large"));
        }
        self.admin_request(method, &path, body.as_ref())
    }
}

type Route = (Method, String, Option<Value>);
fn get(path: impl Into<String>) -> Route {
    (Method::GET, path.into(), None)
}
fn post(path: impl Into<String>, body: impl Serialize) -> Route {
    (Method::POST, path.into(), Some(json!(body)))
}
fn put(path: impl Into<String>, body: impl Serialize) -> Route {
    (Method::PUT, path.into(), Some(json!(body)))
}

/// The request of each command; `base` is the path of its Space.
fn route(base: &str, command: AdministrationCommand) -> RemoteResult<Route> {
    use AdministrationCommand::*;
    Ok(match command {
        OrganisationSettings => get("v3/admin/organisations/settings"),
        ConfigureOrganisations { request } => put("v3/admin/organisations/settings", request),
        ListLenses => get("v3/lenses"),
        LensCatalog => get("v3/lenses/catalog"),
        InstallLens { request } => post("v3/lenses", request),
        RetireLens { pin } => post(format!("v3/lenses/{}/retire", lens(&pin)?), json!({})),
        RevokeLens { pin } => post(format!("v3/lenses/{}/revoke", lens(&pin)?), json!({})),
        ProjectLenses => get(format!("{base}/lenses")),
        ConfigureLenses { request } => put(format!("{base}/lenses"), request),
        LensPacket { pin } => get(format!("{base}/lenses/{}", lens(&pin)?)),
        FilePreview { request } => post(format!("{base}/preview"), request),
        ListOrganisationTeams => get(format!("{base}/organisation-teams")),
        CreateOrganisationTeam { request } => post(format!("{base}/organisation-teams"), request),
        UpdateOrganisationTeam { team, request } => put(
            format!("{base}/organisation-teams/{}", org_team(&team)?),
            request,
        ),
        ArchiveOrganisationTeam { team, request } => post(
            format!("{base}/organisation-teams/{}/archive", org_team(&team)?),
            request,
        ),
        AssignOrganisationTeam { team, request } => put(
            format!("{base}/organisation-teams/{}/assignment", org_team(&team)?),
            request,
        ),
        PolicyManagement {} => get(format!("{base}/policy-management")),
        ListTeams {} => get(format!("{base}/teams")),
        EligibleTeamMembers {} => get(format!("{base}/teams/eligible-members")),
        TeamHistory {
            team: id,
            after,
            limit,
            anchor,
        } => {
            if !(1..=100).contains(&limit)
                || after > 1000
                || anchor.is_some_and(|a| a > 1000 || a < after)
            {
                return Err(invalid("invalid team history page"));
            }
            let anchor = anchor.map(|a| format!("&anchor={a}")).unwrap_or_default();
            let page = format!("after={after}&limit={limit}{anchor}");
            get(format!("{base}/teams/{}/history?{page}", team(&id)?))
        }
        CreateTeam { request } => post(format!("{base}/teams"), request),
        UpdateTeam { team: id, request } => put(format!("{base}/teams/{}", team(&id)?), request),
        ArchiveTeam { team: id, request } => {
            post(format!("{base}/teams/{}/archive", team(&id)?), request)
        }
        Metrics {} => get("v3/admin/metrics"),
        InvitationInbox { after } => get(format!("v3/invitations?after={after}")),
        ListInvitations { after } => get(format!("{base}/invitations?after={after}")),
        InviteMember { request } => post(format!("{base}/invitations"), request),
        DecideInvitation {
            invitation,
            decision,
        } => {
            if !is_digest(&invitation, "invitation:")
                || !matches!(decision.as_str(), "accept" | "reject" | "revoke")
            {
                return Err(invalid("invalid invitation decision"));
            }
            post(
                format!("v3/invitations/{invitation}/actions"),
                json!({"action":decision}),
            )
        }
        StorageBudget { space: None } => get("v3/admin/storage-budget"),
        StorageBudget { space: Some(space) } => {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("spaceId", space.as_str())
                .finish();
            get(format!("v3/admin/storage-budget?{query}"))
        }
        ListAccounts => get("v3/auth/accounts"),
        CreateAccount { request } => post("v3/auth/accounts", request),
        RevokeAccount { principal_id } => post(
            "v3/auth/accounts/revoke",
            json!({"principalId":principal_id}),
        ),
        CreateService { request } => post("v3/auth/service-accounts", request),
        RotateService { request } => post("v3/auth/service-accounts/rotate", request),
        ListTokens => get("v3/auth/tokens"),
        RevokeToken { token_id } => post("v3/auth/tokens/revoke", json!({"tokenId":token_id})),
        GrantMember { request } => post(format!("{base}/members"), request),
        Protection { layer } => get(format!("{base}/layers/{layer}/protection")),
        ConfigureProtection { layer, request } => {
            put(format!("{base}/layers/{layer}/protection"), request)
        }
        ListWebhooks => get(format!("{base}/webhooks")),
        CreateWebhook { request } => post(format!("{base}/webhooks"), request),
        WebhookDeliveries { webhook: id } => {
            get(format!("{base}/webhooks/{}/deliveries", webhook(&id)?))
        }
        RotateWebhook { webhook: id } => post(
            format!("{base}/webhooks/{}/rotate", webhook(&id)?),
            json!({}),
        ),
        DisableWebhook { webhook: id } => post(
            format!("{base}/webhooks/{}/disable", webhook(&id)?),
            json!({}),
        ),
        ReplayWebhook {
            webhook: id,
            delivery_id,
        } => post(
            format!("{base}/webhooks/{}/replay", webhook(&id)?),
            json!({"deliveryId":delivery_id}),
        ),
        Notifications { after } => get(format!("{base}/notifications?after={after}")),
        MarkNotificationsRead { last_sequence } => post(
            format!("{base}/notifications/read"),
            json!({"lastSequence":last_sequence}),
        ),
    })
}

fn lens(pin: &layrs_lens_sdk::LensPin) -> RemoteResult<String> {
    pin.validate().map_err(|_| invalid("invalid Lens pin"))?;
    // SDK identifiers/version syntax contains no URL separators or query characters.
    Ok(format!("{}/{}/{}", pin.lens_id, pin.version, pin.digest))
}
fn org_team(value: &str) -> RemoteResult<&str> {
    if !is_digest(value, "org-team:") {
        return Err(invalid("invalid organisation team identifier"));
    }
    Ok(value)
}
fn team(value: &str) -> RemoteResult<&str> {
    if !is_digest(value, "team:") {
        return Err(invalid("invalid team identifier"));
    }
    Ok(value)
}
fn webhook(value: &str) -> RemoteResult<&str> {
    if !value.starts_with("webhook:") || !is_plain(value, 8..=128, b"-_:") {
        return Err(invalid("invalid webhook identifier"));
    }
    Ok(value)
}
fn invalid(message: &'static str) -> NativeRemoteError {
    NativeRemoteError::Invalid(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn team_commands_have_closed_scoped_roles_and_explicit_versions() {
        let request = json!({"idempotencyKey":"teams-client-test-001","expectedVersion":0,"name":"Engineering","role":"member","memberPrincipalIds":[]});
        let command: AdministrationCommand =
            serde_json::from_value(json!({"action":"createTeam","request":request})).unwrap();
        assert!(command.needs_space());
        assert_eq!(
            serde_json::to_value(command).unwrap()["request"]["expectedVersion"],
            0
        );
        let mut invalid = request.clone();
        invalid["role"] = json!("administrator");
        assert!(serde_json::from_value::<NativeTeamRequest>(invalid).is_err());
        let mut invalid = request;
        invalid["token"] = json!("not-a-secret-storage-field");
        assert!(serde_json::from_value::<NativeTeamRequest>(invalid).is_err());
        assert!(team(&format!("team:{}", "a".repeat(64))).is_ok());
        assert!(team(&format!("team:{}", "A".repeat(64))).is_err());
        assert!(team("team:../other").is_err());
    }
    #[test]
    fn metrics_is_an_explicit_global_read_without_project_or_secret_fields() {
        let command: AdministrationCommand =
            serde_json::from_value(json!({"action":"metrics"})).unwrap();
        assert!(!command.needs_space());
        assert!(matches!(command, AdministrationCommand::Metrics {}));
        assert!(serde_json::from_value::<AdministrationCommand>(
            json!({"action":"metrics","token":"forbidden"})
        )
        .is_err());
    }
}
