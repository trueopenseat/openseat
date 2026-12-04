//! The variants of a document (stage 3d): listed with their values, their
//! schedule, their address and what each serves. Variants are declared in
//! the project file; nothing here changes them.

use super::{ApiResult, Caller, Role, ok, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::{DeploymentRepo, RunRepo};
use openseat_types::api::Timestamp;
use openseat_types::api::schedules::ScheduleState;
use openseat_types::api::tokens::Needed;
use openseat_types::api::variants::{Variant, VariantOutput, VariantSchedule, variant_url};
use openseat_types::params::{ParamDecls, VariantName};
use openseat_types::settings::VariantSettings;
use serde_json::{Map, Value as Json};
use std::sync::Arc;

/// `GET /spaces/{name}/variants`, for whoever may read the space's
/// settings: its viewers too, since a variant's values are settings
/// (C16).
pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Viewer, Needed::Read).await?;
    Ok(ok(&variants_of(&app, &granted.space).await?))
}

/// The space's variants, by name.
pub async fn variants_of(app: &App, space: &model::Space) -> ApiResult<Vec<Variant>> {
    if space.settings.variants.is_empty() {
        return Ok(Vec::new());
    }
    let declared = match space.active_version_id {
        Some(id) => app.store.version(id).await?.map(|v| v.params),
        None => None,
    };
    let url = app.deployer.primary_url(space).await?;
    let mut shown = Vec::with_capacity(space.settings.variants.len());
    for (name, settings) in &space.settings.variants {
        let output = app
            .store
            .current_output(space.id, name.as_str())
            .await?
            .map(|output| VariantOutput {
                run_id: output.run_id,
                version: u32::try_from(output.version_number).unwrap_or(u32::MAX),
                published_at: Timestamp::from_millis(output.created_at),
            });
        shown.push(Variant {
            name: name.as_str().to_owned(),
            params: complete_values(declared.as_ref(), settings),
            schedule: schedule_of(settings, declared.is_some()),
            address: variant_url(&url, name),
            output,
        });
    }
    Ok(shown)
}

/// The variant's complete values as of the active version's declarations;
/// the values the settings give when they cannot be completed, which a
/// deployment's checks do not let happen.
fn complete_values(declared: Option<&ParamDecls>, settings: &VariantSettings) -> Map<String, Json> {
    let given = settings.given();
    declared
        .and_then(|decls| decls.complete(&given).ok())
        .and_then(|values| match values.to_json_value() {
            Json::Object(values) => Some(values),
            _ => None,
        })
        .unwrap_or(given)
}

/// The variant's own schedule as the settings hold it. Its row, with a
/// pause, belongs to the scheduler; until a variant's schedule can be
/// paused, one with an active version is active.
fn schedule_of(settings: &VariantSettings, deployed: bool) -> Option<VariantSchedule> {
    let job = settings.as_job();
    let parsed = job.parsed_schedule().ok().flatten()?;
    Some(VariantSchedule {
        schedule: parsed.fields().to_owned(),
        timezone: parsed.zone_name().to_owned(),
        state: if deployed {
            ScheduleState::Active
        } else {
            ScheduleState::Waiting
        },
    })
}

/// The variant a query names, if the space has it in its settings.
pub fn known_variant(space: &model::Space, name: &str) -> Option<VariantName> {
    let name = VariantName::parse(name).ok()?;
    space.settings.variants.contains_key(&name).then_some(name)
}
