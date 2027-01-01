//! `GET /meta`: what a client must know before it signs in.

use super::ok;
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use openseat_types::api::API_VERSION;
use openseat_types::api::meta::{ContentMode, Limits, Meta, ProviderInfo};
use openseat_types::project::SCHEMA_VERSION;
use std::sync::Arc;

pub fn meta_of(app: &App) -> Meta {
    let content = &app.config.content;
    Meta {
        server_version: openseat_types::VERSION.to_owned(),
        api_versions: vec![API_VERSION.to_owned()],
        project_schema_versions: vec![SCHEMA_VERSION],
        content_mode: content.mode,
        content_domain: match content.mode {
            ContentMode::Subdomain => content.domain.clone(),
            ContentMode::SameOrigin | ContentMode::Host => None,
        },
        content_host: match content.mode {
            ContentMode::Host => content.host.clone(),
            ContentMode::Subdomain | ContentMode::SameOrigin => None,
        },
        // Optional features the operator turned on, for clients that show
        // or hide a part by them (the dashboard's Notifications part).
        features: if app.notifications.is_some() {
            vec!["notifications".to_owned()]
        } else {
            Vec::new()
        },
        limits: Some(Limits {
            bundle_bytes: app.config.limits.bundle_size.as_bytes(),
            bundle_files: u64::from(app.config.limits.bundle_files),
        }),
        // Those that can be used, each with its kind (`pam` too): a client
        // that sees one signs in through the browser, where a `pam`
        // provider has a form of its own, or names a `pam` provider in the
        // password exchange.
        providers: app
            .auth
            .providers()
            .into_iter()
            .filter(|p| p.problem.is_none())
            .map(|p| ProviderInfo {
                id: p.id,
                name: p.name,
                kind: Some(p.kind),
            })
            .collect(),
        galaxies: app.config.galaxies.enabled,
    }
}

pub async fn get(State(app): State<Arc<App>>) -> Response {
    ok(&meta_of(&app))
}
