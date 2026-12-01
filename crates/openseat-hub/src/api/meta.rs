//! `GET /meta`: what a client must know before it signs in.

use super::ok;
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use openseat_types::api::API_VERSION;
use openseat_types::api::meta::{ContentMode, Limits, Meta};
use openseat_types::project::SCHEMA_VERSION;
use std::sync::Arc;

pub fn meta_of(app: &App) -> Meta {
    let content = &app.config.content;
    Meta {
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        api_versions: vec![API_VERSION.to_owned()],
        project_schema_versions: vec![SCHEMA_VERSION],
        content_mode: content.mode,
        content_domain: match content.mode {
            ContentMode::Subdomain => content.domain.clone(),
            ContentMode::SameOrigin => None,
        },
        features: Vec::new(),
        limits: Some(Limits {
            bundle_bytes: app.config.limits.bundle_size.as_bytes(),
            bundle_files: u64::from(app.config.limits.bundle_files),
        }),
    }
}

pub async fn get(State(app): State<Arc<App>>) -> Response {
    ok(&meta_of(&app))
}
