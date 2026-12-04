//! `GET /interpreters`: the operator's interpreters and tools (stage 3b).
//! Versions only: where they are on the host is not shown.

use super::{ApiResult, Caller, ok};
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use openseat_types::api::interpreters::{InterpreterVersion, Interpreters, ToolVersion};
use openseat_types::api::tokens::Needed;
use std::sync::Arc;

pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.p.require(Needed::Read, None)?;
    let versions = |list: &[openseat_types::config::Interpreter]| {
        list.iter()
            .map(|i| InterpreterVersion {
                version: i.version.clone(),
            })
            .collect()
    };
    let config = &app.config;
    Ok(ok(&Interpreters {
        python: versions(&config.interpreters.python),
        r: versions(&config.interpreters.r),
        tools: config
            .tools
            .installed
            .iter()
            .map(|t| ToolVersion {
                name: t.name.clone(),
                version: t.version.clone(),
            })
            .collect(),
    }))
}
