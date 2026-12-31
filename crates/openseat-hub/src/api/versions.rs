//! Versions of a space, and rolling back to one.

use super::changes::change_out;
use super::{ApiResult, Caller, Json, Query, accepted, not_found, ok, page};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::IntegrationRepo;
use openseat_types::api::versions::{ActivateVersion, Program, Version};
use openseat_types::api::{PageQuery, Timestamp};
use openseat_types::plan::{EnvironmentPlan, VersionPlan};
use std::sync::Arc;

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let items = versions_of(&app, &granted.space).await?;
    Ok(ok(&page(
        items,
        |v| v.number.to_string(),
        query.after.as_deref(),
        query.limit,
    )?))
}

/// A rollback as a review showed it: the version by its id and the one that
/// serves as the review gave it, by the same rules as [`activate`], with the
/// role and the token's reach asked of the person now.
pub async fn activate_shown(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    version: openseat_types::id::VersionId,
    serving: Option<openseat_types::id::VersionId>,
    keep_settings: bool,
    shown_revision: Option<i64>,
) -> ApiResult<Response> {
    let granted = caller.space(app, name).await?;
    let change = app
        .deployer
        .activate_version_shown(
            granted.space.id,
            caller.user_id(),
            version,
            serving,
            keep_settings,
            shown_revision,
            super::asked(caller, &granted.space),
        )
        .await?;
    app.space_changed(&granted.space);
    Ok(accepted(&change_out(app, change, &granted.space.name)))
}

pub async fn activate(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, number)): Path<(String, String)>,
    Json(body): Json<ActivateVersion>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let number: u32 = number
        .parse()
        .map_err(|_| not_found("version with this number"))?;
    let change = app
        .deployer
        .activate_version(
            granted.space.id,
            caller.user_id(),
            number,
            body.keep_settings,
            super::asked(&caller, &granted.space),
        )
        .await?;
    app.space_changed(&granted.space);
    Ok(accepted(&change_out(&app, change, &granted.space.name)))
}

/// The versions of a space, newest first, as the API lists them.
pub async fn versions_of(
    app: &App,
    space: &openseat_store::model::Space,
) -> ApiResult<Vec<Version>> {
    let active = space.active_version_id;
    // Without one that nobody can roll back to yet.
    let mut versions = app.deployer.versions_of(space.id).await?;
    // Newest first.
    versions.sort_by_key(|v| std::cmp::Reverse(v.number));
    let mut items: Vec<Version> = Vec::with_capacity(versions.len());
    for v in versions {
        let source = app
            .store
            .version_source(v.id)
            .await?
            .map(crate::api::sources::deployed_source_out);
        items.push(Version {
            program: program_of(&v),
            id: v.id,
            number: u32::try_from(v.number).unwrap_or(u32::MAX),
            bundle_id: v.bundle_id,
            active: Some(v.id) == active,
            interpreter_version: interpreter_of(&v).map(str::to_owned),
            source,
            trigger: app.store.version_trigger(v.id).await?,
            created_at: Timestamp::from_millis(v.created_at),
            image: image_ref(app, v.backend.as_deref(), v.image_id.as_deref()).await?,
            backend: v.backend,
            not_understood: v.not_understood.map(str::to_owned),
        });
    }
    Ok(items)
}

/// The interpreter or toolchain of the version. An uploaded program has
/// neither, and an empty text is stored for it.
fn interpreter_of(version: &model::Version) -> Option<&str> {
    version
        .interpreter_version
        .as_deref()
        .filter(|text| !text.is_empty())
}

/// Where the program of the version came from, by its plan: `None` for a
/// version with an interpreter or no environment. So it is for an uploaded
/// program that no Hub checked, which a changed database may hold: nothing
/// is known of it, and it is never started.
pub fn program_of(version: &model::Version) -> Option<Program> {
    match version.plan.environment()? {
        EnvironmentPlan::RustCargo { .. } => Some(Program::Built {
            toolchain: interpreter_of(version).map(str::to_owned),
        }),
        EnvironmentPlan::PrebuiltBinary { .. } => uploaded_of(&version.plan),
        EnvironmentPlan::ElixirMix { .. } => {
            let (elixir, otp) = interpreter_of(version)
                .map(model::read_elixir_version)
                .unzip();
            Some(Program::Elixir {
                elixir: elixir.map(str::to_owned),
                otp: otp.flatten().map(str::to_owned),
            })
        }
        EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. } => None,
    }
}

/// What the Hub found of the uploaded program of the plan, if it brings one
/// that was checked.
pub fn uploaded_of(plan: &VersionPlan) -> Option<Program> {
    let EnvironmentPlan::PrebuiltBinary {
        checked: Some(found),
        ..
    } = plan.environment()?
    else {
        return None;
    };
    Some(Program::Uploaded {
        sha256: found.sha256.clone(),
        size: found.size,
        arch: found.arch.clone(),
        linking: found.linking.clone(),
        glibc: found.glibc.clone(),
    })
}

/// The image a version runs on (stage 4.3): its id, and the name its row
/// on the version's backend was first seen under; the id stands for the
/// name when the row is gone.
pub async fn image_ref(
    app: &App,
    backend: Option<&str>,
    id: Option<&str>,
) -> ApiResult<Option<openseat_types::api::images::ImageRef>> {
    use openseat_store::repo::ImageRepo;
    let Some(id) = id else {
        return Ok(None);
    };
    let name = match backend {
        Some(backend) => app.store.image(backend, id).await?.map(|row| row.name),
        None => None,
    };
    Ok(Some(openseat_types::api::images::ImageRef {
        name: name.unwrap_or_else(|| id.to_owned()),
        id: id.to_owned(),
    }))
}
