//! Mail (stage 3a): a space's mail settings, a user's own switch, and the
//! administrator's test mail.

use super::{ApiResult, Caller, Json, Query, Role, invalid, ok, space_for, users::user_out};
use crate::state::App;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use openseat_store::repo::MailRepo;
use openseat_types::api::mail::{
    MailQuery, MailSettings, SetMailOff, SetMailSettings, TestMail, TestMailResult,
    parse_variant_if_match,
};
use openseat_types::api::tokens::Needed;
use openseat_types::api::{IF_MATCH, parse_if_match};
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
    let Some(variant) = query.variant else {
        return Ok(ok(&app.deployer.mail_settings(granted.space.id).await?));
    };
    if variant.is_empty() {
        return Err(super::schedules::empty_variant());
    }
    let shown = app
        .deployer
        .variant_mail_settings(granted.space.id, &variant)
        .await?;
    Ok(ok(&of_variant(shown, variant)))
}

/// A variant's settings as the API shows them: named, and saying whether
/// they are its own. Two empty lists are removed, so a variant has
/// settings of its own exactly when they have a revision.
fn of_variant(settings: MailSettings, variant: String) -> MailSettings {
    MailSettings {
        own: Some(settings.revision > 0),
        variant: Some(variant),
        ..settings
    }
}

/// The revision an update of `variant`'s settings was made against. For
/// the space's own, the bare revision; for a variant's, the variant's
/// name with it (`apac:1`), since every variant's revisions count on their
/// own. One read for another variant is refused as out of date.
fn revision_for(headers: &HeaderMap, variant: &str) -> ApiResult<i64> {
    let value = headers
        .get(IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            invalid(
                "This update needs an `If-Match` header with the `revision` you read, so that \
                 it cannot undo someone else's change.",
            )
        })?;
    if variant.is_empty() {
        return parse_if_match(value).ok_or_else(|| {
            invalid("`If-Match` must be the `revision` of the resource, a number.")
        });
    }
    let Some((read_for, revision)) = parse_variant_if_match(value) else {
        return Err(invalid(
            "`If-Match` for a variant's mail settings is its name and the `revision` you read, \
             such as `apac:1`.",
        ));
    };
    if read_for != variant {
        return Err(Error::new(
            ErrorCode::ConflictRevision,
            "`If-Match` holds the revision of another variant's mail settings. Read this \
             variant's settings again and send their revision.",
        )
        .into());
    }
    Ok(revision)
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<MailQuery>,
    headers: HeaderMap,
    Json(body): Json<SetMailSettings>,
) -> ApiResult<Response> {
    let named = query.variant.is_some();
    let variant = query.variant.unwrap_or_default();
    set(&app, &caller, &name, named, &variant, &body, |variant| {
        revision_for(&headers, variant)
    })
    .await
}

/// Sets the mail settings, as `PUT` does: `variant` is the variant's name
/// (empty for the space's own; `named` says whether the request gave the
/// query at all, so that an empty name is refused), and `revision_read` gives
/// the revision of those settings that the caller read (a request's
/// `If-Match`; a review's, DB-26 (2): the one it noted), asked for once the
/// caller's role is known.
pub async fn set(
    app: &App,
    caller: &Caller,
    name: &str,
    named: bool,
    variant: &str,
    body: &SetMailSettings,
    revision_read: impl FnOnce(&str) -> ApiResult<i64>,
) -> ApiResult<Response> {
    let granted = space_for(app, &caller.p, name, Role::Owner, Needed::Deploy).await?;
    super::spaces::refuse_without_type(&granted.space)?;
    if named && variant.is_empty() {
        return Err(super::schedules::empty_variant());
    }
    let revision = revision_read(variant)?;
    let shown = app
        .deployer
        .set_variant_mail_settings(granted.space.id, variant, caller.user_id(), revision, body)
        .await?;
    if variant.is_empty() {
        return Ok(ok(&shown));
    }
    Ok(ok(&of_variant(shown, variant.to_owned())))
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
