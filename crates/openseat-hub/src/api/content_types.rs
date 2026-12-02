//! Content types: the list, and detection for `openseat init`.

use super::{ApiResult, Caller, Json, invalid, ok};
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use openseat_content::{FileOutcome, Origin, SettingType as DefinedType, TypeInfo};
use openseat_types::api::content_types::{
    ContentType, ContentTypeList, DetectMatch, DetectRequest, DetectResponse,
    MAX_DETECT_CONTENT_BYTES, MAX_DETECT_FILES, SettingType, SkippedDefinition, TypeOrigin,
    TypeSetting,
};
use openseat_types::api::spaces::SpaceKind;
use openseat_types::api::tokens::Needed;
use std::sync::Arc;

fn type_out(info: TypeInfo) -> ContentType {
    ContentType {
        name: info.name,
        kind: if info.kind == "job" {
            SpaceKind::Job
        } else {
            SpaceKind::Service
        },
        slot_unit: info.slot_unit,
        api_version: info.api_version,
        definition_version: info.definition_version,
        settings: info
            .settings
            .into_iter()
            .map(|s| {
                let setting = TypeSetting {
                    setting_type: match s.kind {
                        DefinedType::String => SettingType::String,
                        DefinedType::Version => SettingType::Version,
                        DefinedType::Path => SettingType::Path,
                        DefinedType::Int => SettingType::Int,
                        DefinedType::Bool => SettingType::Bool,
                    },
                    default: s.default,
                    doc: s.doc,
                };
                (s.name, setting)
            })
            .collect(),
        origin: match info.origin {
            Origin::Builtin => TypeOrigin::Builtin,
            Origin::Operator => TypeOrigin::Operator,
        },
        file: (info.origin == Origin::Operator).then_some(info.file),
        unstable: info.unstable,
        load_error: info.load_error,
    }
}

pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.p.require(Needed::Read, None)?;
    // The names of the operator's files and what is wrong with them are
    // for administrators: an error quotes lines of a definition.
    let admin = caller.require_admin().is_ok();
    let items = app
        .registry
        .list()
        .into_iter()
        .map(type_out)
        .map(|mut item| {
            if !admin {
                item.file = None;
                item.load_error = None;
            }
            item
        })
        .collect();
    // A skipped file whose earlier definition is in use is shown with
    // that type, as its `load_error`.
    let skipped = if admin {
        app.registry
            .files()
            .into_iter()
            .filter(|f| f.outcome == FileOutcome::Skipped && f.content_type.is_none())
            .map(|f| SkippedDefinition {
                file: f.file_name,
                error: f.error.unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(ok(&ContentTypeList { items, skipped }))
}

pub async fn detect(
    State(app): State<Arc<App>>,
    // Before the body, which is read only for a caller who may read.
    super::operator_types::ReadingCaller(_caller): super::operator_types::ReadingCaller,
    Json(request): Json<DetectRequest>,
) -> ApiResult<Response> {
    if !request.within_limits() {
        return Err(invalid(format!(
            "A detect request lists at most {MAX_DETECT_FILES} files and carries at most \
             {MAX_DETECT_CONTENT_BYTES} bytes of file contents; send the files nearest the \
             project's root."
        )));
    }
    let registry = Arc::clone(&app.registry);
    // Definitions are evaluated on a thread of their own: an evaluation
    // may take its whole time limit.
    let matches = tokio::task::spawn_blocking(move || {
        let facts = request.into_facts();
        registry.detect(&facts)
    })
    .await
    .map_err(|_| invalid("The project could not be examined; try again."))?;
    Ok(ok(&DetectResponse::sorted(
        matches
            .into_iter()
            .map(|m| DetectMatch {
                content_type: m.content_type,
                reason: m.reason,
                priority: m.priority,
            })
            .collect(),
    )))
}
