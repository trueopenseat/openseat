//! The spaces of a galaxy: its bounds, making a space in it, moving one in,
//! and the two steps of moving one out (galaxies design, §4, GX-16 to GX-18).
//!
//! Each act is made on the row of the space that the caller was checked
//! against, and on its revision: a space that moved, or whose access
//! changed, between the two is refused with `conflict.revision`.

use super::access::access_out;
use super::attachments::attachment_out;
use super::galaxies::galaxy_out;
use super::route_table::check::{Granted, GrantedGalaxy};
use super::sources::source_out;
use super::spaces::{list_for, made, space_to};
use super::{
    ApiResult, Caller, IfMatch, Json, Query, created, invalid, no_content, not_found, ok, user_name,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::galaxies::{galaxy_not_found, no_offer};
use openseat_deploy::NewOwner;
use openseat_store::model::{MoveTo, Space, SpaceOffer};
use openseat_store::repo::{AccessRepo, IntegrationRepo, SpaceRepo, UserRepo};
use openseat_types::ErrorCode;
use openseat_types::api::Timestamp;
use openseat_types::api::galaxies::{Accepted, NoFields, Offer, PutBounds, PutOffer, Stays};
use openseat_types::api::spaces::{CreateSpace, SpaceListQuery};
use openseat_types::permissions::Perm;
use std::sync::Arc;

pub async fn put_bounds(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<PutBounds>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, held } = caller.any_galaxy(&app, &name).await?;
    let changed = app
        .auth
        .set_galaxy_bounds(&caller.p, galaxy.id, revision, body)
        .await?;
    Ok(ok(&galaxy_out(&app, changed, held).await?))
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
async fn moved(app: &App, caller: &Caller, space: &Space, to: MoveTo) -> ApiResult<Granted> {
    let space = app
        .deployer
        .move_space(space.id, space.revision, to, caller.user_id())
        .await?;
    app.space_changed(&space);
    as_it_is(app, space).await
}

pub async fn adopt(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((galaxy, name)): Path<(String, String)>,
    Json(NoFields {}): Json<NoFields>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, granted) =
        caller.space_to_adopt(&app, &galaxy, &name).await?;
    app.auth
        .may_adopt(&caller.p, &galaxy, &granted.space)
        .await?;
    let moved = moved(&app, &caller, &granted.space, MoveTo::Galaxy(galaxy.id)).await?;
    Ok(ok(&space_to(&app, &caller, moved).await?))
}

/// The offer as the API shows it: the space, its galaxy and who made it, and
/// nothing else of the space.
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
    })
}

pub async fn put_offer(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((galaxy, name)): Path<(String, String)>,
    Json(body): Json<PutOffer>,
) -> ApiResult<Response> {
    let (_, granted) = caller.galaxy_space(&app, &galaxy, &name).await?;
    // Before the account is looked up, whose answer says whether there is one.
    app.auth.may_offer(&caller.p, &granted.space).await?;
    let to = app.store.user_by_name(&body.to_user).await?;
    let to = to
        .filter(|user| !user.disabled)
        .ok_or_else(|| not_found("user with this name"))?;
    let offer = app.auth.offer_space(&caller.p, &granted.space, &to).await?;
    Ok(ok(&offer_out(&app, &offer, &granted.space).await?))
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

/// `GET /offers`: the live offers to the caller.
pub async fn offers(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    let mut out = Vec::new();
    for (offer, space) in app.auth.offers_to(&caller.p).await? {
        out.push(offer_out(&app, &offer, &space).await?);
    }
    Ok(ok(&out))
}

pub async fn accept(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(NoFields {}): Json<NoFields>,
) -> ApiResult<Response> {
    let (offer, space) = caller.offered(&app, &name).await?;
    app.auth.may_accept(&caller.p, &offer, &space).await?;
    let to = MoveTo::Offered(caller.user_id());
    let owned = moved(&app, &caller, &space, to)
        .await
        .map_err(|e| match e.0.code {
            // Withdrawn since it was read.
            ErrorCode::RequestNotFound => no_offer().into(),
            _ => e,
        })?;
    let stays = stays(&app, &caller, &owned).await?;
    let space = space_to(&app, &caller, owned).await?;
    Ok(ok(&Accepted { space, stays }))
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

/// What stayed with a space that moved out of its galaxy, each list if the
/// credential reads it by the route of its own.
async fn stays(app: &App, caller: &Caller, owned: &Granted) -> ApiResult<Stays> {
    let id = owned.space.id;
    let settings = caller.holds_in(app, owned, Perm::SpaceSettingsRead);
    let secrets = app.store.list_secrets(id).await?;
    let source = app.store.source(id).await?;
    let mut attachments = Vec::new();
    for attached in app.store.attachments(id).await? {
        let integration = app.store.integration(attached.integration_id).await?;
        let name = integration.map(|i| i.name).unwrap_or_default();
        attachments.push(attachment_out(app, &attached, &name).await);
    }
    let access = access_out(app, &owned.space, owned.rules.clone()).await?;
    Ok(Stays {
        secret_count: secrets.len() as u64,
        secrets: settings.then(|| secrets.into_iter().map(|s| s.name).collect()),
        attachments: settings.then_some(attachments),
        has_source: source.is_some(),
        source: match &source {
            Some(source) if settings => Some(source_out(app, source).await?),
            _ => None,
        },
        rules: caller
            .holds_in(app, owned, Perm::SpaceAccessRead)
            .then_some(access.rules),
    })
}
