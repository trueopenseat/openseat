//! Mail (stage 3a): a space's mail settings, a user's own switch, and the
//! administrator's test mail.

use super::{ApiResult, Caller, IfMatch, Json, Query, Role, ok, space_for, users::user_out};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::repo::MailRepo;
use openseat_types::api::mail::{MailQuery, SetMailOff, SetMailSettings, TestMail, TestMailResult};
use openseat_types::api::tokens::Needed;
use openseat_types::mail::Address;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<MailQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    let variant = query.variant.as_deref().unwrap_or("");
    Ok(ok(&app
        .deployer
        .variant_mail_settings(granted.space.id, variant)
        .await?))
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<MailQuery>,
    IfMatch(revision): IfMatch,
    Json(body): Json<SetMailSettings>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    super::spaces::refuse_without_type(&granted.space)?;
    let variant = query.variant.as_deref().unwrap_or("");
    Ok(ok(&app
        .deployer
        .set_variant_mail_settings(granted.space.id, variant, caller.user_id(), revision, &body)
        .await?))
}

/// `openseat account mail off|on`: applies to every mail the Hub would
/// send the caller.
pub async fn me(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<SetMailOff>,
) -> ApiResult<Response> {
    caller.p.require(Needed::Deploy, None)?;
    let user = app
        .store
        .set_mail_off(caller.user_id(), body.off, app.now())
        .await?;
    Ok(ok(&user_out(&app, user, None).await?))
}

/// Sends one mail at once, without the outbox, and says what the server
/// answered.
pub async fn test(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<TestMail>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let Some(sender) = app.mail.clone() else {
        return Err(Error::new(
            ErrorCode::MailNotConfigured,
            "this Hub sends no mail: `email.host` is not set, or the mail settings cannot be \
             used; run `openseat-hub check`",
        )
        .into());
    };
    let to = Address::parse(&body.to)?;
    let message = openseat_mail::compose_test(&app.config.server.hub_host, to);
    let result = match sender.deliver(&message).await {
        Ok(answer) => TestMailResult {
            accepted: true,
            answer: Some(answer),
            error: None,
        },
        Err(error) => TestMailResult {
            accepted: false,
            answer: None,
            error: Some(error.message),
        },
    };
    Ok(ok(&result))
}
