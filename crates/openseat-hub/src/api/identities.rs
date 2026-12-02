//! The identities of an account at sign-in providers: how an
//! administrator moves an account to a provider.

use super::{ApiResult, Caller, Json, created, invalid, no_content, not_found, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::UserRepo;
use openseat_types::api::identities::{Identity, LinkIdentity};
use std::sync::Arc;

fn identity_out(identity: model::Identity) -> Identity {
    Identity {
        id: identity.id.to_string(),
        provider: identity.provider,
        subject: identity.subject,
    }
}

async fn by_name(app: &App, name: &str) -> ApiResult<model::User> {
    app.store
        .user_by_name(name)
        .await?
        .ok_or_else(|| not_found("user with this name"))
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let user = by_name(&app, &name).await?;
    let identities = app.auth.list_identities(&caller.p, user.id).await?;
    let out: Vec<Identity> = identities.into_iter().map(identity_out).collect();
    Ok(ok(&out))
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<LinkIdentity>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let user = by_name(&app, &name).await?;
    let identity = app
        .auth
        .link_identity(
            &caller.p,
            user.id,
            &body.provider,
            &body.subject,
            body.remove_password,
        )
        .await?;
    Ok(created(&identity_out(identity)))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let user = by_name(&app, &name).await?;
    let id: model::IdentityId = id
        .parse()
        .map_err(|_| invalid("The identity id is not valid."))?;
    app.auth.unlink_identity(&caller.p, user.id, id).await?;
    Ok(no_content())
}
