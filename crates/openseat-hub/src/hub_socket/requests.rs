//! The requests of the Hub socket (§5 of the stage 2b design).

use super::{Answer, UnitContext, error_answer, json_answer};
use crate::safeguards::Asked;
use crate::state::App;
use crate::web::consent::grant_holds;
use http::{Method, StatusCode};
use openseat_deploy::approval;
use openseat_integrations::TokenProblem;
use openseat_store::model::{Attachment, Connection, Grant, Integration, Owner, Space, SpaceKind};
use openseat_store::repo::{
    AddressRepo, DeploymentRepo, GalaxyRepo, IntegrationRepo, RunRepo, SessionRepo, SpaceRepo,
    UserRepo,
};
use openseat_types::api::hub_socket::{
    AttachedAs, CONNECT_PAGE_PATH, TokenAnswer, TokenRequest, return_path_problem,
};
use openseat_types::api::integrations::ConnectionState;
use openseat_types::api::integrations::IntegrationKind;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::api::{ErrorBody, Timestamp};
use openseat_types::id::{AddressId, InstanceId, SpaceId, UserId};
use openseat_types::ports::SignPurpose;
use openseat_types::{Error, ErrorCode};

/// A refusal, with the address of the connect page where it has one.
struct Refusal {
    error: ErrorBody,
    url: Option<String>,
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self {
            error: error.into(),
            url: None,
        }
    }
}

impl From<crate::api::ApiError> for Refusal {
    fn from(error: crate::api::ApiError) -> Self {
        Self {
            error: *error.0,
            url: None,
        }
    }
}

impl From<openseat_store::repo::StoreError> for Refusal {
    fn from(e: openseat_store::repo::StoreError) -> Self {
        // The Hub cannot decide: the answer says so, and nothing is given.
        // What the database said stays in the Hub's log: the application
        // is the adversary.
        tracing::warn!("a request on a Hub socket could not be decided: {e}");
        Self::from(Error::new(
            ErrorCode::IntegrationUnavailable,
            "the Hub could not decide: its database did not answer; try again in a moment",
        ))
    }
}

fn refuse(code: ErrorCode, message: impl Into<String>) -> Refusal {
    Refusal::from(Error::new(code, message))
}

pub async fn route(
    app: &App,
    context: &UnitContext,
    method: &Method,
    path: &str,
    body: &[u8],
) -> Answer {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        (&Method::POST, ["v1", "integrations", name, "token"]) => {
            token_request(app, context, name, body).await
        }
        (&Method::GET, ["v1", "space"]) => own_state(app, context, Own::Space).await,
        (&Method::GET, ["v1", "space", "instances"]) => {
            own_state(app, context, Own::Instances).await
        }
        (&Method::GET, ["v1", "space", "versions"]) => own_state(app, context, Own::Versions).await,
        (&Method::POST, ["v1", "space", "runs"]) => own_state(app, context, Own::Run).await,
        _ => error_answer(
            Error::new(
                ErrorCode::RequestNotFound,
                format!("the Hub socket has no `{method} {path}`"),
            ),
            None,
        ),
    }
}

/// The integration label of the metric for a request whose integration
/// was not found: the name in the request's path is the application's
/// choice, and would make the metric's labels unbounded.
pub const UNKNOWN_INTEGRATION: &str = "unknown";

async fn token_request(app: &App, context: &UnitContext, name: &str, body: &[u8]) -> Answer {
    let space_name = match app.store.space(context.space).await {
        Ok(Some(space)) => space.name.to_string(),
        _ => context.space.to_string(),
    };
    let mut found = None;
    let result = token(app, context, name, body, &mut found).await;
    let label = match &result {
        Ok(_) => "ok",
        Err(refusal) => refusal.error.code.as_str(),
    };
    if let Some(metrics) = &app.metrics {
        metrics.token_request(
            &space_name,
            found.as_deref().unwrap_or(UNKNOWN_INTEGRATION),
            label,
        );
    }
    match result {
        Ok(answer) => json_answer(StatusCode::OK, &answer),
        Err(refusal) => error_answer(refusal.error, refusal.url),
    }
}

fn not_attached(name: &str) -> Refusal {
    refuse(
        ErrorCode::IntegrationNotAttached,
        format!(
            "the integration `{}` is not attached to this space in a way that fits the request",
            name.escape_default()
        ),
    )
}

async fn token(
    app: &App,
    context: &UnitContext,
    name: &str,
    body: &[u8],
    found: &mut Option<String>,
) -> Result<TokenAnswer, Refusal> {
    let request: TokenRequest = if body.iter().all(u8::is_ascii_whitespace) {
        TokenRequest::default()
    } else {
        serde_json::from_slice(body).map_err(|e| {
            refuse(
                ErrorCode::RequestInvalid,
                format!("the body is not a token request: {e}"),
            )
        })?
    };
    let return_path = request.return_path.as_deref().unwrap_or("/");
    if let Some(why) = return_path_problem(return_path) {
        return Err(refuse(
            ErrorCode::RequestInvalid,
            format!("`return` cannot be used: {why}"),
        ));
    }
    let now = app.now();
    let space = app
        .store
        .space(context.space)
        .await?
        .ok_or_else(|| not_attached(name))?;
    // Who controls a space of an owner that this release cannot read is not
    // known here. No grant counts, and none is deleted.
    if space.owner == Owner::Unknown {
        return Err(crate::api::changed_elsewhere(&space).into());
    }
    // C50: no external token while a backend of the Hub is unprotected,
    // whichever way the integration is attached (viewer, service, owner,
    // and the owner's in a variant's run), decided now.
    app.refuse_unprotected(Some(&space), Asked::Token)?;
    let integration = app
        .store
        .integration_by_name(name)
        .await?
        .ok_or_else(|| not_attached(name))?;
    *found = Some(integration.name.clone());
    let attachment = app
        .store
        .attachment(space.id, integration.id)
        .await?
        .ok_or_else(|| not_attached(name))?;
    match attachment.attached_as {
        AttachedAs::Viewer => {
            // B12 holds now, not only when the integration was attached.
            if let Some(why) =
                crate::api::attachments::viewer_attachment_problem(app, &space).await?
            {
                return Err(refuse(ErrorCode::IntegrationNotAttached, why));
            }
            viewer_token(
                app,
                &space,
                &integration,
                request.identity.as_deref(),
                return_path,
                now,
            )
            .await
        }
        AttachedAs::Service => {
            if integration.kind != IntegrationKind::Service {
                return Err(not_attached(name));
            }
            // Asked again just before the token leaves the Hub.
            app.refuse_unprotected(Some(&space), Asked::Token)?;
            let token = app
                .integrations
                .service_token(&integration, now)
                .await
                .map_err(|e| {
                    refuse(
                        ErrorCode::IntegrationUnavailable,
                        format!("no token from {}: {}", integration.display_name, e.message),
                    )
                })?;
            Ok(TokenAnswer {
                access_token: token.expose().to_owned(),
                token_type: "bearer".to_owned(),
                expires_at: None,
                scopes: integration.scopes.clone(),
                account: integration.name.clone(),
            })
        }
        AttachedAs::Owner => owner_token(app, &space, &integration, &attachment, now).await,
    }
}

/// The one answer for every identity token that gives nothing (§5): which
/// check failed is not the application's to know.
fn identity_invalid() -> Refusal {
    refuse(
        ErrorCode::IntegrationIdentityInvalid,
        "the identity token cannot be used; send the `X-OpenSeat-Identity` header of the \
         request being handled as `identity`",
    )
}

/// The user and the address an identity token names, if it is genuine,
/// names this space and its content session is going.
async fn identity(
    app: &App,
    space: &Space,
    token: Option<&str>,
    now: i64,
) -> Result<(UserId, Option<AddressId>), Refusal> {
    let invalid = identity_invalid;
    let token = token.ok_or_else(invalid)?;
    let payload = app
        .signer
        .verify(SignPurpose::Identity, token)
        .ok_or_else(invalid)?;
    let claims: serde_json::Value = serde_json::from_slice(&payload).map_err(|_| invalid())?;
    let user: UserId = claims
        .get("user_id")
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse().ok())
        .ok_or_else(invalid)?;
    let named_space: SpaceId = claims
        .get("space_id")
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse().ok())
        .ok_or_else(invalid)?;
    if named_space != space.id {
        return Err(invalid());
    }
    let session_id = claims
        .get("content_session")
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse().ok())
        .ok_or_else(invalid)?;
    let content = app
        .store
        .content_session(session_id)
        .await?
        .ok_or_else(invalid)?;
    if content.expires_at <= now || content.at.is_some_and(|at| at.space_id != space.id) {
        return Err(invalid());
    }
    let session = app
        .store
        .session(content.session_id)
        .await?
        .ok_or_else(invalid)?;
    if session.user_id != user || session.expires_at <= now {
        return Err(invalid());
    }
    Ok((user, content.at.map(|at| at.address_id)))
}

/// The viewer whom the identity token names, who is signed in and may open
/// the space, as everything is stored now.
async fn viewer(
    app: &App,
    space: &Space,
    token: Option<&str>,
    now: i64,
) -> Result<(UserId, Option<AddressId>), Refusal> {
    let (user, address) = identity(app, space, token, now).await?;
    match app.auth.cache().user_may_open(user, space.id).await {
        Some(true) => Ok((user, address)),
        Some(false) => Err(identity_invalid()),
        None => Err(refuse(
            ErrorCode::IntegrationUnavailable,
            "the Hub could not decide the viewer's access: its database did not answer",
        )),
    }
}

/// The page a viewer is sent to, on the Hub host.
async fn connect_url(
    app: &App,
    space: &Space,
    integration: &Integration,
    address: Option<AddressId>,
    return_path: &str,
) -> Result<String, Refusal> {
    let address = match address {
        Some(id) => Some(id),
        None => app
            .store
            .addresses_of_space(space.id)
            .await?
            .into_iter()
            .find(|a| a.is_primary)
            .map(|a| a.id),
    };
    let encode = openseat_integrations::template::encode_component;
    let mut url = format!(
        "{}{CONNECT_PAGE_PATH}?space={}&integration={}",
        app.hub_origin,
        space.id,
        encode(&integration.name)
    );
    if let Some(address) = address {
        url.push_str(&format!("&address={address}"));
    }
    url.push_str(&format!("&return={}", encode(return_path)));
    Ok(url)
}

/// Why a connection gives no token, as an answer.
fn connection_problem(connection: Option<&Connection>, display: &str) -> Option<Error> {
    match connection {
        None => Some(Error::new(
            ErrorCode::IntegrationNotConnected,
            format!("no account at {display} is connected; send the viewer to `url`"),
        )),
        Some(c) if c.state != ConnectionState::Ok => Some(Error::new(
            ErrorCode::IntegrationReconnectNeeded,
            format!("the connection to {display} must be made again; send the viewer to `url`"),
        )),
        Some(_) => None,
    }
}

async fn hand_out(
    app: &App,
    user: UserId,
    integration: &Integration,
    now: i64,
    url: Option<String>,
) -> Result<TokenAnswer, Refusal> {
    // C50, asked again just before the token leaves the Hub: a probe may
    // have found a backend unprotected since the request began.
    app.refuse_unprotected(None, Asked::Token)?;
    let token = app
        .integrations
        .access_token(user, integration, now)
        .await
        .map_err(Refusal::from)?;
    let token = match token {
        Ok(token) => token,
        Err(TokenProblem::Reconnect(_)) => {
            let connection = app.store.connection(user, integration.id).await?;
            let error = connection_problem(connection.as_ref(), &integration.display_name)
                .unwrap_or_else(|| {
                    Error::new(
                        ErrorCode::IntegrationReconnectNeeded,
                        format!(
                            "the connection to {} must be made again",
                            integration.display_name
                        ),
                    )
                });
            return Err(Refusal {
                error: error.into(),
                url,
            });
        }
        Err(TokenProblem::Unavailable(why)) => {
            return Err(refuse(
                ErrorCode::IntegrationUnavailable,
                format!("{} did not answer: {why}", integration.display_name),
            ));
        }
    };
    // What the token is: read after a refresh, which changes it.
    let connection = app.store.connection(user, integration.id).await?;
    Ok(TokenAnswer {
        access_token: token.expose().to_owned(),
        token_type: "bearer".to_owned(),
        expires_at: connection
            .as_ref()
            .and_then(|c| c.tokens.access_expires_at)
            .map(Timestamp::from_millis),
        scopes: connection
            .as_ref()
            .map(|c| c.granted_scopes.clone())
            .unwrap_or_default(),
        account: connection.map(|c| c.account_name).unwrap_or_default(),
    })
}

/// The grant, if it is still what the viewer agreed to, as everything is
/// stored now; one that is not is deleted. The galaxy is read last: a change
/// of its control that was made before this was asked is seen.
async fn still_holding(app: &App, grant: Option<Grant>) -> Result<Option<Grant>, Refusal> {
    let Some(grant) = grant else {
        return Ok(None);
    };
    let connection = app
        .store
        .connection(grant.user_id, grant.integration_id)
        .await?;
    let space = app.store.space(grant.space_id).await?;
    let galaxy = match space.as_ref().map(|s| s.owner) {
        Some(Owner::Galaxy(id)) => app.store.galaxy(id).await?,
        _ => None,
    };
    if let (Some(connection), Some(space)) = (&connection, &space) {
        if space.owner == Owner::Unknown {
            return Err(crate::api::changed_elsewhere(space).into());
        }
        if grant_holds(&grant, connection, space, galaxy.as_ref()) {
            return Ok(Some(grant));
        }
    }
    app.store.delete_grant(grant.id).await?;
    Ok(None)
}

async fn viewer_token(
    app: &App,
    space: &Space,
    integration: &Integration,
    identity_token: Option<&str>,
    return_path: &str,
    now: i64,
) -> Result<TokenAnswer, Refusal> {
    let (user, address) = viewer(app, space, identity_token, now).await?;
    let url = connect_url(app, space, integration, address, return_path).await?;
    let connection = app.store.connection(user, integration.id).await?;
    if let Some(error) = connection_problem(connection.as_ref(), &integration.display_name) {
        return Err(Refusal {
            error: error.into(),
            url: Some(url),
        });
    }
    let consent_needed = || Refusal {
        error: ErrorBody::from(Error::new(
            ErrorCode::IntegrationConsentNeeded,
            format!(
                "the viewer has not agreed that this space may use their {} account; send \
                 them to `url`",
                integration.display_name
            ),
        )),
        url: Some(url.clone()),
    };
    // A grant lapses when what it was given for changed (B10, GX-62).
    let grant = app.store.grant(user, space.id, integration.id).await?;
    let grant = still_holding(app, grant)
        .await?
        .ok_or_else(consent_needed)?;
    let answer = hand_out(app, user, integration, now, Some(url.clone())).await?;
    // The service may have taken its time. The viewer may have signed out
    // meanwhile, or be disabled, or not open the space any more; and the
    // grant may have ended: with a move, a detachment, a change of who
    // controls the galaxy, or by the viewer. The token then stays in the Hub.
    viewer(app, space, identity_token, app.now()).await?;
    let grant = app.store.grant_by_id(grant.id).await?;
    let grant = still_holding(app, grant)
        .await?
        .ok_or_else(consent_needed)?;
    app.store.touch_grant(grant.id, now).await?;
    Ok(answer)
}

async fn owner_token(
    app: &App,
    space: &Space,
    integration: &Integration,
    attachment: &Attachment,
    now: i64,
) -> Result<TokenAnswer, Refusal> {
    if space.kind != SpaceKind::Job || integration.kind != IntegrationKind::User {
        return Err(not_attached(&integration.name));
    }
    // A galaxy has no account whose token this could be (GX-19).
    let Some(owner_id) = space.owner.user() else {
        return Err(not_attached(&integration.name));
    };
    let not_approved = |why: &str| {
        refuse(
            ErrorCode::IntegrationOwnerApprovalNeeded,
            format!(
                "{why}; the owner approves the space's current state with `openseat \
                 integrations approve {}`",
                space.name
            ),
        )
    };
    // Attached by an earlier owner: not this owner's consent (L1).
    if attachment.attached_by != owner_id {
        return Err(not_approved(
            "the integration was attached by someone who is not the space's owner",
        ));
    }
    match app.store.user(owner_id).await? {
        Some(owner) if !owner.disabled => {}
        _ => return Err(not_approved("the space's owner's account is disabled")),
    }
    let hub = app.store.space_hub(space.id).await?;
    // Every deployment of the space that is not over, not only the newest
    // (L1 of the second review).
    let deploying = app
        .store
        .list_unfinished_deployments()
        .await?
        .iter()
        .any(|d| d.space_id == space.id && !d.state.is_terminal());
    let units = space_units(app, space).await?;
    match approval::owner_token_allowed(
        &hub.approved,
        space,
        deploying,
        units.iter().map(Option::as_deref),
    ) {
        Ok(()) => {}
        Err(approval::Withheld::StateNotApproved) => {
            return Err(not_approved(
                "the space's state is not one its owner put in place or approved",
            ));
        }
        Err(approval::Withheld::Deploying) => {
            return Err(not_approved("a deployment of the space is under way"));
        }
        Err(approval::Withheld::OtherUnit) => {
            return Err(not_approved(
                "a run or an instance of the space runs from another state than the \
                 approved one",
            ));
        }
    }
    let connection = app.store.connection(owner_id, integration.id).await?;
    if let Some(error) = connection_problem(connection.as_ref(), &integration.display_name) {
        return Err(Refusal::from(error));
    }
    let answer = hand_out(app, owner_id, integration, now, None).await?;
    // The space may have another owner since.
    let now = app.store.space(space.id).await?;
    if now.is_none_or(|s| s.owner != space.owner) {
        return Err(not_attached(&integration.name));
    }
    Ok(answer)
}

/// The state each unit of the space was made from (B13): every unit whose
/// socket is served, and as unknown every run or instance the Hub knows of
/// that has no socket served, and every unit of a run that is over but
/// may still be running. Units of a space share a user and can reach
/// each other's sockets, so each of them counts, whichever socket asks.
async fn space_units(app: &App, space: &Space) -> Result<Vec<Option<String>>, Refusal> {
    let bound = app.hub_sockets.units_of(space.id);
    let mut states: Vec<Option<String>> = bound.iter().map(|(_, state)| state.clone()).collect();
    let served = |id: &InstanceId| bound.iter().any(|(b, _)| b == id);
    for run in app.store.list_unfinished_runs().await? {
        if run.space_id != space.id || run.state != RunState::Running {
            continue;
        }
        // A run with values given by anyone but the current owner counts
        // as of an unknown state, whatever state its unit was given at
        // launch: the space may have changed owner since (C27). A variant's
        // run gives no values, but counts so too when its values are no
        // longer those of the variant in the present settings, which the
        // approval covers (C10).
        let mut marked =
            run.params_given && !run.requested_by.is_some_and(|by| space.owner.is_user(by));
        if !marked && !run.variant.is_empty() {
            marked = match app.store.version(run.version_id).await? {
                // What a version this release cannot read declares is not
                // known: the run counts as of an unknown state.
                Some(version) if version.not_understood.is_some() => true,
                Some(version) => {
                    !openseat_deploy::variant_values_hold(space, &version.params, &run)
                }
                None => true,
            };
        }
        match &run.instance_id {
            Some(id) if served(id) && !marked => {}
            _ => states.push(None),
        }
    }
    for instance in crate::api::instances::instances_of(app, space.id) {
        if !served(&instance.id) {
            states.push(None);
        }
    }
    // Units of runs that are over but could not be stopped, until they are
    // known to be gone or their time limit has surely ended them (M2 of
    // the second review).
    for unit in app.store.stray_units(space.id, app.now()).await? {
        if !served(&unit.instance_id) {
            states.push(None);
        }
    }
    Ok(states)
}

enum Own {
    Space,
    Instances,
    Versions,
    Run,
}

async fn own_state(app: &App, context: &UnitContext, what: Own) -> Answer {
    match own(app, context, what).await {
        Ok(answer) => answer,
        Err(refusal) => error_answer(refusal.error, None),
    }
}

async fn own(app: &App, context: &UnitContext, what: Own) -> Result<Answer, Refusal> {
    // The space is read before what was switched on for it: a move switches
    // it off, so nothing is done in the name of the owner of before.
    let space = app
        .store
        .space(context.space)
        .await?
        .ok_or_else(|| refuse(ErrorCode::RequestNotFound, "the space is gone"))?;
    let (owner, who) = match space.owner {
        Owner::User(id) => (Some(id), "its owner"),
        // No account asks for what a galaxy's space does itself (GX-21).
        Owner::Galaxy(_) => (None, "who manages its access"),
        // This release neither shows it its space nor starts a run for it.
        Owner::Unknown => return Err(crate::api::changed_elsewhere(&space).into()),
    };
    let hub = app.store.space_hub(space.id).await?;
    if !hub.self_access {
        return Err(refuse(
            ErrorCode::HubSelfAccessOff,
            format!(
                "the space's access to its own state is off; {who} switches it on with \
                 `openseat settings <space> --self-access on`"
            ),
        ));
    }
    let api = Refusal::from;
    Ok(match what {
        Own::Space => json_answer(
            StatusCode::OK,
            // The space's own socket is not an administrator's.
            &crate::api::spaces::space_out(app, space, owner, false, false)
                .await
                .map_err(api)?,
        ),
        Own::Instances => json_answer(
            StatusCode::OK,
            &crate::api::instances::instances_of(app, space.id),
        ),
        Own::Versions => json_answer(
            StatusCode::OK,
            &crate::api::versions::versions_of(app, &space)
                .await
                .map_err(api)?,
        ),
        Own::Run => {
            let run = app
                .deployer
                .request_run_by(space.id, owner, RunTrigger::SelfAccess)
                .await?;
            json_answer(
                StatusCode::CREATED,
                &crate::api::runs::run_out(app, run, &space.name)
                    .await
                    .map_err(api)?,
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::repo::StoreError;

    #[test]
    fn what_the_database_said_is_not_given_to_the_application() {
        let said = "disk I/O error at /var/lib/openseat/hub.db";
        let refusal = Refusal::from(StoreError::Unavailable(said.to_owned()));
        assert_eq!(refusal.error.code, ErrorCode::IntegrationUnavailable);
        assert!(
            !refusal.error.message.contains("disk"),
            "{}",
            refusal.error.message
        );
        assert!(!refusal.error.message.contains("hub.db"));
    }
}
