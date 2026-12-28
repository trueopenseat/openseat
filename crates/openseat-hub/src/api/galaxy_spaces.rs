//! The spaces of a galaxy: its bounds, making a space in it, moving one in,
//! and the two steps of moving one out (galaxies design, §4, GX-16 to GX-18).
//!
//! Each act is made on the row of the space that the caller was checked
//! against, and on its revision: a space that moved, or whose access
//! changed, between the two is refused with `conflict.revision`.

use super::access::access_out;
use super::attachments::attachment_out;
use super::galaxies::galaxy_out;
use super::reviews::another_object;
use super::route_table::OPEN_IN_A_GALAXY;
use super::route_table::check::{Granted, GrantedGalaxy};
use super::sources::source_out;
use super::spaces::{list_for, made, space_to};
use super::{
    ApiError, ApiResult, Caller, IfMatch, Json, Query, created, invalid, no_content, not_found, ok,
    user_name,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::access::SpaceAccess;
use openseat_auth::galaxies::{galaxy_not_found, no_offer};
use openseat_deploy::NewOwner;
use openseat_store::model::{MoveTo, Owner, Space, SpaceOffer, User, creators_rule};
use openseat_store::repo::{AccessRepo, IntegrationRepo, SpaceRepo, UserRepo};
use openseat_types::api::Timestamp;
use openseat_types::api::galaxies::{Accepted, NoFields, Offer, PutBounds, PutOffer, Stays};
use openseat_types::api::hub_socket::Attachment;
use openseat_types::api::spaces::{CreateSpace, SpaceListQuery};
use openseat_types::id::{GalaxyId, SpaceId};
use openseat_types::permissions::Perm;
use openseat_types::project::Visibility;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

pub async fn put_bounds(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<PutBounds>,
) -> ApiResult<Response> {
    put_bounds_noting(&app, &caller, &name, revision, body, None).await
}

/// [`put_bounds`], and for a review of the galaxy whose id it noted.
pub(super) async fn put_bounds_noting(
    app: &App,
    caller: &Caller,
    name: &str,
    revision: i64,
    body: PutBounds,
    noted: Option<&str>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, held } = caller.any_galaxy(app, name).await?;
    if noted.is_some_and(|noted| galaxy.id.to_string() != noted) {
        return Err(another_object().into());
    }
    let changed = app
        .auth
        .set_galaxy_bounds(&caller.p, galaxy.id, revision, body)
        .await?;
    if noted.is_some() {
        // A review answers with no galaxy: that it cannot be read now is no
        // refusal of what was written.
        return Ok(no_content());
    }
    Ok(ok(&galaxy_out(app, changed, held).await?))
}

/// What a review noted of the space that moves.
pub(super) struct NotedMove<'a> {
    pub space: SpaceId,
    pub revision: i64,
    pub galaxy: &'a str,
    /// The control revision of the galaxy a space moves into: the page shows
    /// its members.
    pub control: Option<i64>,
    /// The account a space is offered to.
    pub to_user: Option<&'a str>,
    /// The offer that is accepted: who made it and when.
    pub offer: Option<(&'a str, i64)>,
}

impl NotedMove<'_> {
    /// Refuses, with `review.object_changed`, another space or galaxy than
    /// the noted ones, and a space that changed.
    fn check(&self, space: &Space, galaxy: Option<GalaxyId>) -> ApiResult<()> {
        let same = space.id == self.space
            && space.revision == self.revision
            && galaxy.is_some_and(|id| id.to_string() == self.galaxy);
        if same {
            Ok(())
        } else {
            Err(another_object().into())
        }
    }
}

/// `GET /galaxies/{galaxy}/spaces`: `GET /spaces` of this galaxy, which the
/// path alone names.
pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<SpaceListQuery>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    if query.galaxy.is_some() {
        return Err(invalid(
            "The path names the galaxy already; leave `galaxy` out of the query.",
        ));
    }
    let query = SpaceListQuery {
        galaxy: Some(galaxy.name.to_string()),
        ..query
    };
    Ok(ok(&list_for(&app, &caller.p, &query).await?))
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<CreateSpace>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    app.auth.require_galaxies_everywhere(&caller.p).await?;
    let visibility = body.visibility.unwrap_or(Visibility::Private);
    if visibility != Visibility::Private {
        // By who could give it to the space once it is made: its maker is a
        // collaborator in it, and what else it holds the galaxy gives.
        let rule = creators_rule(SpaceId::new(), caller.user_id(), app.now());
        let made = SpaceAccess {
            owner: Owner::Galaxy(galaxy.id),
            visibility: Visibility::Private,
            rules: &[rule],
        };
        caller.case_in_a_new_space(&body.name, &made, OPEN_IN_A_GALAXY)?;
        app.auth
            .check_new_visibility(&caller.p, &body.name, &made, visibility)?;
    }
    let owner = NewOwner::Galaxy {
        galaxy: galaxy.id,
        creator: caller.user_id(),
    };
    let space = made(&app, body, owner).await.map_err(|e| match e.0.code {
        // Deleted since it was read.
        ErrorCode::RequestNotFound => galaxy_not_found().into(),
        _ => e,
    })?;
    Ok(created(
        &space_to(&app, &caller, as_it_is(&app, space).await?).await?,
    ))
}

/// The space with its rules as they are stored now.
async fn as_it_is(app: &App, space: Space) -> ApiResult<Granted> {
    let rules = app.store.list_access_rules(space.id).await?;
    Ok(Granted { space, rules })
}

/// Moves the space, on the revision of this row.
///
/// The move and what the Hub forgets of the space after it are one task: a
/// client that goes away stops neither. The Hub forgets on every outcome,
/// since an error does not say that the space did not move.
async fn moved(app: &Arc<App>, caller: &Caller, space: &Space, to: MoveTo) -> ApiResult<Space> {
    let (app, space) = (Arc::clone(app), space.clone());
    let (by, client) = (caller.user_id(), Some(caller.ctx.client));
    let moving = tokio::spawn(async move {
        let moving = app
            .deployer
            .move_space(space.id, space.revision, to, by, client);
        let moved = moving.await;
        app.space_changed(&space);
        moved
    });
    let moved = moving.await.map_err(|e| {
        Error::new(
            ErrorCode::DeployInterrupted,
            format!("the move of the space stopped: {e}"),
        )
    })?;
    Ok(moved?)
}

/// What was read of a space that has moved, or nothing when the read failed:
/// the move stands, and its answer does not say otherwise.
fn read_after<T, E: Into<ApiError>>(space: &Space, what: &str, read: Result<T, E>) -> Option<T> {
    read.map_err(|e| {
        let e: ApiError = e.into();
        tracing::warn!(space = %space.name, "{what} could not be read after the move: {}", e.0.message);
    })
    .ok()
}

pub async fn adopt(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((galaxy, name)): Path<(String, String)>,
    Json(NoFields {}): Json<NoFields>,
) -> ApiResult<Response> {
    adopt_noting(&app, &caller, &galaxy, &name, None).await
}

/// [`adopt`], and for a review on what it noted.
pub(super) async fn adopt_noting(
    app: &Arc<App>,
    caller: &Caller,
    galaxy: &str,
    name: &str,
    noted: Option<&NotedMove<'_>>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, granted) = caller.space_to_adopt(app, galaxy, name).await?;
    app.auth
        .may_adopt(&caller.p, &galaxy, &granted.space)
        .await?;
    if let Some(noted) = noted {
        noted.check(&granted.space, Some(galaxy.id))?;
        if noted.control != Some(galaxy.control_revision) {
            return Err(another_object().into());
        }
    }
    let space = moved(app, caller, &granted.space, MoveTo::Galaxy(galaxy.id)).await?;
    let shown = async { space_to(app, caller, as_it_is(app, space).await?).await };
    // The answer is the space, and nothing of it can be left out.
    let shown = shown.await;
    if noted.is_some() {
        // A review answers with no space: the move is made.
        let shown = read_after(&granted.space, "the space", shown);
        return Ok(shown.map_or_else(no_content, |space| ok(&space)));
    }
    let shown = shown.map_err(|e: ApiError| {
        let said = format!(
            "The space `{}` was moved into the galaxy `{}`, and could not be read afterwards. \
             Look at it again; do not move it again. {}",
            granted.space.name, galaxy.name, e.0.message
        );
        Error::new(e.0.code, said)
    })?;
    Ok(ok(&shown))
}

/// The offer as the galaxy's side sees it: the space, its galaxy and who made
/// it, and nothing else of the space.
async fn offer_out(app: &App, offer: &SpaceOffer, space: &Space) -> ApiResult<Offer> {
    let galaxy = match space.owner.galaxy() {
        Some(id) => app.store.galaxy_name(id).await?,
        None => None,
    };
    Ok(Offer {
        space: space.name.clone(),
        galaxy: galaxy
            .and_then(|name| name.parse().ok())
            .ok_or_else(no_offer)?,
        to_user: user_name(app, offer.to_user).await,
        by_user: user_name(app, offer.by_user).await,
        expires_at: Timestamp::from_millis(offer.expires_at),
        secret_count: None,
        attachment_count: None,
        rule_count: None,
        has_source: None,
    })
}

/// The offer as the account it is made to sees it: also how much comes with
/// the space, and no name of it.
pub(super) async fn offer_to_its_account(
    app: &App,
    offer: &SpaceOffer,
    space: &Space,
) -> ApiResult<Offer> {
    let store = &app.store;
    let rules = store.list_access_rules(space.id).await?;
    let stay = rules.iter().filter(|rule| !rule.galaxy_bound).count();
    Ok(Offer {
        secret_count: Some(store.list_secrets(space.id).await?.len() as u64),
        attachment_count: Some(store.attachments(space.id).await?.len() as u64),
        rule_count: Some(stay as u64),
        has_source: Some(store.source(space.id).await?.is_some()),
        ..offer_out(app, offer, space).await?
    })
}

pub async fn put_offer(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((galaxy, name)): Path<(String, String)>,
    Json(body): Json<PutOffer>,
) -> ApiResult<Response> {
    put_offer_noting(&app, &caller, (&galaxy, &name), &body.to_user, None).await
}

/// The enabled account that a space is offered to.
pub(super) async fn receiver(app: &App, name: &str) -> ApiResult<User> {
    let to = app.store.user_by_name(name).await?;
    to.filter(|user| !user.disabled)
        .ok_or_else(|| not_found("user with this name"))
}

/// [`put_offer`], and for a review on what it noted.
pub(super) async fn put_offer_noting(
    app: &App,
    caller: &Caller,
    (galaxy, name): (&str, &str),
    to_user: &str,
    noted: Option<&NotedMove<'_>>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, granted) = caller.galaxy_space(app, galaxy, name).await?;
    // Before the account is looked up, whose answer says whether there is one.
    app.auth.may_offer(&caller.p, &granted.space).await?;
    let to = receiver(app, to_user).await?;
    if let Some(noted) = noted {
        noted.check(&granted.space, Some(galaxy.id))?;
        if noted.to_user != Some(to.id.to_string().as_str()) {
            return Err(another_object().into());
        }
    }
    let offer = app.auth.offer_space(&caller.p, &granted.space, &to).await?;
    let shown = offer_out(app, &offer, &granted.space).await;
    if noted.is_some() {
        let shown = read_after(&granted.space, "its offer", shown);
        return Ok(shown.map_or_else(no_content, |offer| ok(&offer)));
    }
    Ok(ok(&shown?))
}

pub async fn delete_offer(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((galaxy, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let (_, granted) = caller.galaxy_space(&app, &galaxy, &name).await?;
    app.auth.withdraw_offer(&caller.p, &granted.space).await?;
    Ok(no_content())
}

/// `GET /galaxies/{galaxy}/offers`: the live offers of the galaxy's spaces.
/// One of a space that the caller may not open is left out, as the list of
/// the spaces leaves the space out.
pub async fn offers_made(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    let mut out = Vec::new();
    for (offer, space) in app.auth.offers_in(galaxy.id).await? {
        let rules = app.store.list_access_rules(space.id).await?;
        let of = Granted { space, rules };
        if caller.holds_in(&app, &of, Perm::SpaceOpen) {
            out.push(offer_out(&app, &offer, &of.space).await?);
        }
    }
    Ok(ok(&out))
}

/// `GET /offers`: the live offers to the caller.
pub async fn offers(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    let mut out = Vec::new();
    for (offer, space) in app.auth.offers_to(&caller.p).await? {
        out.push(offer_to_its_account(&app, &offer, &space).await?);
    }
    Ok(ok(&out))
}

pub async fn accept(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(NoFields {}): Json<NoFields>,
) -> ApiResult<Response> {
    accept_noting(&app, &caller, &name, None).await
}

/// [`accept`], and for a review on what it noted. An offer that is withdrawn
/// and made again, with nothing else changed, between the check and the move
/// is the same to whoever accepts it.
pub(super) async fn accept_noting(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    noted: Option<&NotedMove<'_>>,
) -> ApiResult<Response> {
    let (offer, space) = caller.offered(app, name).await?;
    app.auth.may_accept(&caller.p, &offer, &space).await?;
    if let Some(noted) = noted {
        noted.check(&space, space.owner.galaxy())?;
        if noted.offer != Some((offer.by_user.to_string().as_str(), offer.created_at)) {
            return Err(another_object().into());
        }
    }
    let to = MoveTo::Offered(caller.user_id());
    let space = moved(app, caller, &space, to)
        .await
        .map_err(|e| match e.0.code {
            // Withdrawn since it was read.
            ErrorCode::RequestNotFound => no_offer().into(),
            _ => e,
        })?;
    let stays = stays(app, caller, &space).await;
    let shown = async { space_to(app, caller, as_it_is(app, space.clone()).await?).await };
    let shown = read_after(&space, "the space", shown.await);
    Ok(ok(&Accepted {
        space: shown,
        stays,
    }))
}

pub async fn decline(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(NoFields {}): Json<NoFields>,
) -> ApiResult<Response> {
    let (offer, space) = caller.offered(&app, &name).await?;
    app.auth.decline_offer(&caller.p, &offer, &space).await?;
    Ok(no_content())
}

/// What stayed with a space that moved out of its galaxy, each part if the
/// credential reads it by the route of its own, and if it can be read now.
async fn stays(app: &App, caller: &Caller, space: &Space) -> Stays {
    let mut stays = Stays {
        secret_count: None,
        secrets: None,
        attachments: None,
        has_source: None,
        source: None,
        rules: None,
    };
    let owned = as_it_is(app, space.clone()).await;
    let Some(owned) = read_after(space, "who opens the space", owned) else {
        return stays;
    };
    if caller.holds_in(app, &owned, Perm::SpaceSettingsRead) {
        let secrets = app.store.list_secrets(space.id).await;
        if let Some(secrets) = read_after(space, "its secrets", secrets) {
            stays.secret_count = Some(secrets.len() as u64);
            stays.secrets = Some(secrets.into_iter().map(|s| s.name).collect());
        }
        let attached = attachments_of(app, space.id).await;
        stays.attachments = read_after(space, "its attachments", attached);
        let source = app.store.source(space.id).await;
        if let Some(source) = read_after(space, "its source", source) {
            stays.has_source = Some(source.is_some());
            if let Some(source) = source {
                let shown = source_out(app, &source).await;
                stays.source = read_after(space, "its source", shown);
            }
        }
    }
    if caller.holds_in(app, &owned, Perm::SpaceAccessRead) {
        let access = access_out(app, space, owned.rules).await;
        stays.rules = read_after(space, "its rules", access).map(|access| access.rules);
    }
    stays
}

async fn attachments_of(app: &App, space: SpaceId) -> ApiResult<Vec<Attachment>> {
    let mut shown = Vec::new();
    for attached in app.store.attachments(space).await? {
        let integration = app.store.integration(attached.integration_id).await?;
        let name = integration.map(|i| i.name).unwrap_or_default();
        shown.push(attachment_out(app, &attached, &name).await);
    }
    Ok(shown)
}
