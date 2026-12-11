//! `GET /admin/backends` and `POST /admin/backends/{name}/state`: the
//! backends of the Hub, and their state (stage 4, C29, C31).

use super::{ApiError, ApiResult, Caller, Json, ok};
use crate::state::{App, config_protections};
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_exec::Established;
use openseat_exec::Work;
use openseat_store::repo::BackendRepo;
use openseat_types::api::Timestamp;
use openseat_types::api::backends::{
    BackendInfo, BackendState, ProtectionInfo, ProtectionLevel, SetBackendState,
};
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

/// `GET /api/v1/admin/backends`.
pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    Ok(ok(&backend_infos(&app).await?))
}

/// `POST /api/v1/admin/backends/{name}/state`.
pub async fn set_state(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<SetBackendState>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let info = apply_state(&app, &name, body.state, caller.user_id(), None).await?;
    Ok(ok(&info))
}

/// Sets a backend's state as `by`, and forgets what is cached about its
/// spaces: the work of the route, also made for a review.
pub(super) async fn apply_state(
    app: &App,
    name: &str,
    state: BackendState,
    by: openseat_types::id::UserId,
    expect: Option<(i64, BackendState)>,
) -> Result<BackendInfo, ApiError> {
    let made = app
        .deployer
        .set_backend_state_expecting(name, state, by, expect)
        .await;
    // A space's pages answer from its backend's state: forget what is
    // cached about every space on it, also when a step of the change failed
    // after the state was written.
    if let Ok(spaces) = app.store.spaces_on(name).await {
        for space in spaces {
            app.resolver.invalidate_space(space);
            app.auth.cache().invalidate(space);
        }
    }
    app.resolver.invalidate_all();
    made?;
    Ok(backend_infos(app)
        .await?
        .into_iter()
        .find(|info| info.name == name)
        .ok_or_else(|| Error::new(ErrorCode::RequestNotFound, format!("no backend `{name}`")))?)
}

/// Every backend as the API shows it: the configured ones first, in the
/// order of the configuration, then those the database records and the
/// configuration no longer has, as `missing`.
pub async fn backend_infos(app: &App) -> Result<Vec<BackendInfo>, ApiError> {
    infos(app, true).await
}

/// [`backend_infos`] for `admin status`, which is shown also while the
/// database cannot be read: what the store would say (the state, the
/// spaces, when the protections were recorded, the backends no longer
/// configured) is left at nothing, and what the Hub knows itself (kind,
/// flags, protections, warning) is shown all the same.
pub async fn status_backend_infos(app: &App) -> Vec<BackendInfo> {
    infos(app, false).await.unwrap_or_default()
}

/// A read from the store: its error when `strict`, else `fallback`.
async fn read<T, E>(
    strict: bool,
    fallback: T,
    read: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, ApiError>
where
    ApiError: From<E>,
{
    match read.await {
        Ok(value) => Ok(value),
        Err(e) if strict => Err(e.into()),
        Err(_) => Ok(fallback),
    }
}

async fn infos(app: &App, strict: bool) -> Result<Vec<BackendInfo>, ApiError> {
    let recorded = read(strict, Vec::new(), app.store.backends()).await?;
    let counts = read(strict, Default::default(), app.store.space_counts()).await?;
    let mut infos = Vec::new();
    for entry in openseat_exec::kinds::entries(&app.config) {
        let name = entry.name.clone();
        // A state the store cannot give is shown as not known.
        let state = read(strict, BackendState::Unknown, app.backends.state_of(&name)).await?;
        // What the safeguards read: a protection a probe left pending
        // shows what the last probe that decided it found when that was
        // missing or partial, and `pending` otherwise, which is what a
        // deployment that requires it reads (C109).
        let caps = app.protection_caps(&name);
        let live = app.capabilities(&name);
        let required = app.required_protections(&name);
        let protections = caps
            .as_ref()
            .map(|caps| {
                caps.protections
                    .iter()
                    .filter_map(|report| {
                        let name = config_protections(&[report.protection])
                            .into_iter()
                            .next()?;
                        let now = live
                            .as_ref()
                            .and_then(|live| live.report(report.protection));
                        let at = |work| {
                            app.safeguards
                                .decided_at(&entry.name, report.protection, work)
                                .map(Timestamp::from_millis)
                        };
                        let column =
                            |work| shown(report.of(work), now.map(|r| r.of(work)), at(work));
                        Some(ProtectionInfo {
                            name,
                            instances: column(Work::Instances),
                            builds: column(Work::Builds),
                            runs: column(Work::Runs),
                            required: required.contains(&name),
                            decided_at: at(Work::Instances)
                                .or_else(|| at(Work::Builds))
                                .or_else(|| at(Work::Runs)),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let established_at = read(strict, None, app.store.protections(&name))
            .await?
            .map(|check| Timestamp::from_millis(check.checked_at));
        infos.push(BackendInfo {
            kind: entry.kind.as_str().to_owned(),
            state,
            default: name == app.backends.default_name(),
            // What the backend declares (C38), not what its kind is.
            testing_only: caps.as_ref().is_some_and(|caps| caps.testing_only),
            // What the backend is established to lack now (C50).
            unprotected: app.backend_unprotected(&name),
            warning: caps.as_ref().and_then(|caps| caps.warning.clone()),
            protections,
            established_at,
            spaces: counts.get(&name).copied().unwrap_or(0),
            instances: read(strict, 0, instances_on(app, &name)).await?,
            publishers: entry.publishers.clone(),
            name,
        });
    }
    for row in recorded {
        if infos.iter().any(|info| info.name == row.name) {
            continue;
        }
        infos.push(BackendInfo {
            spaces: counts.get(&row.name).copied().unwrap_or(0),
            instances: read(strict, 0, instances_on(app, &row.name)).await?,
            // Nothing is established for a backend that is not
            // configured, so its spaces are never counted as protected:
            // as the refusals and each space's own record say.
            unprotected: app.backend_unprotected(&row.name),
            name: row.name,
            kind: row.kind,
            state: BackendState::Missing,
            default: false,
            testing_only: false,
            warning: Some(
                "not in the configuration: its spaces are unavailable until its entry is put \
                 back in `[[backends]]`"
                    .to_owned(),
            ),
            protections: Vec::new(),
            established_at: None,
            publishers: Vec::new(),
        });
    }
    Ok(infos)
}

/// The instances the dispatcher runs now for the spaces on `name`.
async fn instances_on(app: &App, name: &str) -> Result<u32, ApiError> {
    let mut count = 0u32;
    for space in app.store.spaces_on(name).await? {
        if let Some(status) = app.dispatcher.status(space) {
            count += status
                .instances
                .iter()
                .filter(|i| !i.state.is_terminal())
                .count() as u32;
        }
    }
    Ok(count)
}

/// What is shown of a protection: `decided`, as the safeguards read it,
/// unless `live`, what the backend declares now and deployments read, is
/// `Pending` while `decided` is present. That is shown `Pending`, with
/// what was last decided and when, not as present (C109).
pub(crate) fn shown(
    decided: &Established,
    live: Option<&Established>,
    at: Option<Timestamp>,
) -> ProtectionLevel {
    match live {
        Some(Established::Pending { reason }) if decided.is_present() => {
            let was = crate::state::established_text(decided);
            let when = at.map(|at| format!(" at {at}")).unwrap_or_default();
            ProtectionLevel::Pending {
                reason: format!("{reason}; last decided {was}{when}"),
            }
        }
        _ => level(decided),
    }
}

fn level(state: &Established) -> ProtectionLevel {
    match state {
        Established::Tested => ProtectionLevel::Tested,
        Established::Derived { from } => ProtectionLevel::Derived { from: from.clone() },
        Established::Partial { limit } => ProtectionLevel::Partial {
            limit: limit.clone(),
        },
        Established::Missing { reason } => ProtectionLevel::Missing {
            reason: reason.clone(),
        },
        Established::Pending { reason } => ProtectionLevel::Pending {
            reason: reason.clone(),
        },
    }
}
