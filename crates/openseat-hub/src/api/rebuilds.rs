//! Rebuilding spaces (stage 4, C41): `POST /admin/rebuilds`,
//! `GET /admin/rebuilds/{id}` and `POST /admin/rebuilds/{id}/cancel`.
//! Administrators only, with a token that has the `admin` scope.

use super::route_table::check::space_holding;
use super::{ApiResult, Caller, Json, accepted, invalid, not_found, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::repo::{SpaceRepo, VolumeRepo};
use openseat_types::api::rebuilds::RebuildRequest;
use openseat_types::id::{RebuildId, SpaceName};
use openseat_types::permissions::Perm;
use openseat_types::{Error, ErrorCode};
use std::collections::BTreeSet;
use std::sync::Arc;

fn rebuild_id(id: &str) -> ApiResult<RebuildId> {
    id.parse().map_err(|_| not_found("rebuild with this id"))
}

/// Starts a rebuild; `202` with the rebuild, its spaces in order and those
/// skipped with their reasons.
pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<RebuildRequest>,
) -> ApiResult<Response> {
    // A rebuild takes only the spaces the credential opens (AC-18), as
    // they are now.
    let grant = caller.p.grant();
    let in_scope = |name: &SpaceName| grant.covers(Some(name)).contains(Perm::SpaceOpen);
    // A rebuild is a deployment: the scope must give `space.deploy` there.
    let deploys = |name: &SpaceName| grant.covers(Some(name)).contains(Perm::SpaceDeploy);
    // A move builds on its target alone; a rebuild in place on the
    // backend of each space. Only backends with spaces count: a rebuild
    // of all spaces builds nothing on a backend without any (F10 of the
    // review of 4.1-B). Whether both backends of a move implement its
    // three operations is the deployer's check (`request.invalid`,
    // "moves need a kind that supports them"), with the move's others.
    if let Some(to) = &body.to_backend {
        refuse_unless_both_move(&app, &caller, &body, to).await?;
    }
    let backends: BTreeSet<String> = if let Some(to) = &body.to_backend {
        BTreeSet::from([to.clone()])
    } else if let Some(image) = body
        .image
        .as_deref()
        .filter(|_| !body.all && body.spaces.is_empty())
    {
        // The backends that hold a space the rebuild by image takes, and
        // no other (C141(6)). Its refusals (`backend.image_unknown`, …)
        // come from the deployer's choice itself.
        app.deployer
            .backends_of_image_rebuild(image, caller.user_id(), &in_scope)
            .await?
    } else {
        reached_backends(&app, &caller, &body).await?
    };
    for backend in backends {
        // A space on a backend that is no longer configured, or on a
        // stopped one, is skipped by the rebuild with its reason; it does
        // not refuse the rebuild of the others (C32, C59).
        if app.backends.get(&backend).is_none() {
            continue;
        }
        let missing = app.missing_protections_on(&backend, &crate::state::DEPLOYMENT_WORK)?;
        if missing.is_empty() {
            continue;
        }
        let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
        return Err(Error::new(
            ErrorCode::IsolationProtectionMissing,
            format!(
                "This Hub cannot isolate content: the required protection(s) {} are missing. \
                 The operator runs `openseat-hub check` to see what provides them.",
                names.join(", ")
            ),
        )
        .with_detail(serde_json::json!({ "missing": names, "backend": backend }))
        .into());
    }
    let binaries = |name: &SpaceName| super::deploys_binary(&caller, name);
    let rebuild = app
        .deployer
        .start_rebuild(caller.user_id(), body, &in_scope, &deploys, &binaries)
        .await;
    match rebuild {
        Ok(rebuild) => Ok(accepted(&rebuild)),
        Err(refused) => Err(with_its_volumes(&app, &caller, refused).await.into()),
    }
}

/// The refusal to move a space that mounts volumes, with their names for a
/// caller who reads the settings of the space, as its page shows them.
async fn with_its_volumes(app: &App, caller: &Caller, mut refused: Error) -> Error {
    if refused.code != ErrorCode::VolumeBackendMismatch {
        return refused;
    }
    let space = refused.detail.as_ref().and_then(|d| d["space"].as_str());
    let Some(space) = space else {
        return refused;
    };
    // Where they cannot be read, less is told.
    let Ok(Some(space)) = app.store.space_by_name(space).await else {
        return refused;
    };
    let reads = space_holding(app, &caller.p, space.id, Perm::SpaceSettingsRead, "space").await;
    if reads.is_err() {
        return refused;
    }
    let mounts = app.store.mounts_of_space(space.id).await;
    let names: Vec<_> = mounts
        .unwrap_or_default()
        .iter()
        .map(|(_, volume)| format!("`{}`", volume.name))
        .collect();
    if !names.is_empty() {
        refused.message = format!("{}: {}", refused.message, names.join(", "));
    }
    refused
}

/// The backends of the spaces a rebuild by this caller would name, for `all`
/// or by name. A space the caller or its token cannot open counts as one that does not
/// exist: it adds no backend, so no refusal tells of it.
async fn reached_backends(
    app: &App,
    caller: &Caller,
    body: &RebuildRequest,
) -> ApiResult<BTreeSet<String>> {
    let grant = caller.p.grant();
    let in_scope = |name: &SpaceName| grant.covers(Some(name)).contains(Perm::SpaceOpen);
    let spaces = if body.all {
        app.store.list_spaces().await?
    } else {
        let mut named = Vec::new();
        for name in &body.spaces {
            if let Some(space) = app.store.space_by_name(name.as_str()).await? {
                named.push(space);
            }
        }
        named
    };
    let mut on = BTreeSet::new();
    for space in spaces {
        if app
            .deployer
            .rebuild_may_name(caller.user_id(), &space, &in_scope)
            .await?
        {
            on.insert(app.backend_of(&space));
        }
    }
    Ok(on)
}

/// `400` `request.invalid` unless the target and the backend of every
/// space the request names, or of every space for `all`, implement the
/// three operations of a move (C57): `systemd` and `podman` do (4.3-K).
async fn refuse_unless_both_move(
    app: &App,
    caller: &Caller,
    body: &RebuildRequest,
    to: &str,
) -> ApiResult<()> {
    let mut names = reached_backends(app, caller, body).await?;
    names.insert(to.to_owned());
    for name in names {
        let moves = match app.backends.get(&name) {
            Some(_) => app.backends.moves(&name).await?,
            // Not configured: the deployer names it, for the target; a
            // space on such a backend is skipped with its reason.
            None => name != to,
        };
        if !moves {
            let what = if app.backends.get(&name).is_none() {
                format!("This Hub has no backend `{name}`.")
            } else {
                format!("The backend `{name}` is of a kind that cannot move spaces.")
            };
            return Err(invalid(format!(
                "{what} The move is refused: moves need a kind that supports them, \
                 `systemd` or `podman`. Leave out `to_backend` and `allow_weaker` to rebuild \
                 the spaces where they are."
            )));
        }
    }
    Ok(())
}

/// A rebuild with each space's state, deployment and reason. A space the
/// reader or its token cannot open is left out, as the rebuild itself leaves it out when
/// the reader names it: an account with `server.status.read` and no reach
/// learns nothing of the spaces.
pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = rebuild_id(&id)?;
    let Some(mut rebuild) = app.deployer.rebuild(id).await? else {
        return Err(not_found("rebuild with this id"));
    };
    // The spaces are looked up by id, as the rebuild holds them (a name
    // may belong to another space by now), and the account is read once.
    let ids: Vec<_> = match openseat_store::repo::RebuildRepo::rebuild(&app.store, id).await? {
        Some((_, rows)) if rows.len() == rebuild.spaces.len() => {
            rows.into_iter().map(|row| row.space_id).collect()
        }
        // The rows changed under the read: nothing is shown by guesswork.
        _ => Vec::new(),
    };
    let grant = caller.p.grant();
    let reader = app.auth.spaces_opened_now(caller.user_id(), &ids).await?;
    let mut shown = Vec::with_capacity(rebuild.spaces.len());
    if let Some(reader) = reader {
        for (entry, opened) in std::mem::take(&mut rebuild.spaces)
            .into_iter()
            .zip(&reader.opened)
        {
            // A space that is gone is shown to a reader whose roles let it
            // open every space, as it always was to an administrator.
            let may = match opened {
                Some(opened) => *opened,
                None => reader.reaches_all,
            };
            if may && grant.covers(Some(&entry.space)).contains(Perm::SpaceOpen) {
                shown.push(entry);
            }
        }
    }
    rebuild.spaces = shown;
    Ok(ok(&rebuild))
}

/// Stops a rebuild after the deployment under way.
pub async fn cancel(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = rebuild_id(&id)?;
    let rebuild = app.deployer.cancel_rebuild(id, caller.user_id()).await?;
    Ok(ok(&rebuild))
}
