//! `GET /admin/backends` and `POST /admin/backends/{name}/state`: the
//! backends of the Hub, and their state (stage 4, C29, C31).

use super::{ApiError, ApiResult, Caller, Json, ok};
use crate::state::{App, config_protections};
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_exec::Established;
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
    let by = caller.user_id();
    app.deployer
        .set_backend_state(&name, body.state, by)
        .await?;
    // A space's pages answer from its backend's state: forget what is
    // cached about every space on it.
    for space in app.store.spaces_on(&name).await? {
        app.resolver.invalidate_space(space);
        app.auth.cache().invalidate(space);
    }
    app.resolver.invalidate_all();
    let info = backend_infos(&app)
        .await?
        .into_iter()
        .find(|info| info.name == name)
        .ok_or_else(|| Error::new(ErrorCode::RequestNotFound, format!("no backend `{name}`")))?;
    Ok(ok(&info))
}

/// Every backend as the API shows it: the configured ones first, in the
/// order of the configuration, then those the database records and the
/// configuration no longer has, as `missing`.
pub async fn backend_infos(app: &App) -> Result<Vec<BackendInfo>, ApiError> {
    let recorded = app.store.backends().await?;
    let counts = app.store.space_counts().await?;
    let mut infos = Vec::new();
    for entry in openseat_exec::kinds::entries(&app.config) {
        let name = entry.name.clone();
        let state = app.backends.state_of(&name).await?;
        let caps = app.capabilities(&name);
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
                        Some(ProtectionInfo {
                            name,
                            instances: level(&report.instances),
                            builds: level(&report.builds),
                            required: required.contains(&name),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let established_at = app
            .store
            .protections(&name)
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
            instances: instances_on(app, &name).await?,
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
            instances: instances_on(app, &row.name).await?,
            name: row.name,
            kind: row.kind,
            state: BackendState::Missing,
            default: false,
            testing_only: false,
            unprotected: false,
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
