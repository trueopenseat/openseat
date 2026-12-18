//! `POST /auth/token` and `POST /auth/password`: the CLI's sign-in.

use super::{
    ApiResult, Ctx, HostTransport, Json, authenticate, bearer, ctx_of, invalid, no_content, ok,
    parse_json,
};
use crate::state::App;
use axum::extract::{FromRequestParts, State};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::Response;
use bytes::Bytes;
use openseat_types::api::Timestamp;
use openseat_types::api::auth::{
    CHANGE_TOKEN_PREFIX, DashboardTokenRequest, DashboardTokenResponse, PasswordRequest,
    TokenRequest,
};
use openseat_types::{Error, ErrorCode};
use std::convert::Infallible;
use std::sync::Arc;

impl<S: Sync> FromRequestParts<S> for Ctx {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(ctx_of(parts))
    }
}

pub async fn token(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    HostTransport(transport): HostTransport,
    headers: HeaderMap,
    Json(mut request): Json<TokenRequest>,
) -> ApiResult<Response> {
    let issued = if request.provider.is_some() {
        // A host account (stage 3c): the password goes to `openseat-pam`,
        // and the auth crate counts the attempt under the provider's id. A
        // valid token of the account, sent along, stands for the cookie of
        // a known browser.
        app.auth
            .exchange_host_password(&request, ctx.client, transport, bearer(&headers))
            .await
    } else {
        let issued = app.auth.exchange_password(&request, ctx.client).await;
        if let Some(metrics) = &app.metrics {
            let result = issued.as_ref().map(|_| ()).map_err(|e| e.code);
            metrics.sign_in_attempt("local", crate::web::saml::outcome(result));
        }
        issued
    };
    zeroize::Zeroize::zeroize(&mut request.password);
    Ok(ok(&issued?))
}

pub async fn password(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    // An account with a one-time password holds a change token and
    // nothing else; it proves the one-time password was known.
    if let Some(token) = bearer(&headers).filter(|t| t.starts_with(CHANGE_TOKEN_PREFIX)) {
        let request: PasswordRequest = parse_json(&body)?;
        app.auth
            .change_password_with_token(token, &request.new_password, Some(ctx.client))
            .await?;
        return Ok(no_content());
    }
    // Who asks is settled before what they ask is read.
    let p = authenticate(&app, &headers, &ctx).await?;
    // The dashboard's token changes no password (design, §4).
    if p.is_dashboard() {
        return Err(openseat_auth::dashboard::review_required().into());
    }
    let request: PasswordRequest = parse_json(&body)?;
    let Some(current) = &request.current_password else {
        return Err(invalid(
            "Give `current_password` as well: a signed-in user proves the current password to \
             set a new one.",
        ));
    };
    app.auth
        .change_password(
            p.user.id,
            current,
            &request.new_password,
            p.session,
            ctx.client,
        )
        .await?;
    Ok(no_content())
}

/// `POST /auth/dashboard-token`: the dashboard's token for the code and the
/// secret (design, §4). Needs no token.
pub async fn dashboard_token(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    body: Bytes,
) -> ApiResult<Response> {
    // With the dashboard off no token is made (DB-25 (4)).
    if crate::dashboard::origin(&app.config).is_none() {
        return Err(super::not_found("dashboard"));
    }
    let mut request: DashboardTokenRequest = parse_json(&body)?;
    let issued = app
        .auth
        .exchange_dashboard_code(&request.code, &request.secret)
        .await;
    zeroize::Zeroize::zeroize(&mut request.secret);
    let _ = &ctx;
    let issued = issued?;
    Ok(ok(&dashboard_token_answer(&app, issued)))
}

/// `POST /auth/dashboard-token/renew`: a successor for the dashboard token
/// presented, which it replaces.
pub async fn dashboard_renew(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if crate::dashboard::origin(&app.config).is_none() {
        return Err(super::not_found("dashboard"));
    }
    let Some(token) = bearer(&headers) else {
        return Err(Error::new(
            ErrorCode::AuthInvalidCredentials,
            "The request carries no token. Present the dashboard's current token.",
        )
        .into());
    };
    let issued = app
        .auth
        .renew_dashboard_token(token, Some(ctx.client))
        .await?;
    Ok(ok(&dashboard_token_answer(&app, issued)))
}

/// The answer for a dashboard token just issued: the token, when it ends,
/// and how many seconds it has left by the Hub's clock (rounded down, so that
/// a client never counts a token alive that the Hub has ended).
fn dashboard_token_answer(
    app: &App,
    issued: openseat_auth::dashboard::IssuedDashboard,
) -> DashboardTokenResponse {
    let left = issued.expires_at.saturating_sub(app.auth.now()).max(0);
    DashboardTokenResponse {
        token: issued.value,
        expires_at: Timestamp::from_millis(issued.expires_at),
        expires_in: Some(u64::try_from(left / 1000).unwrap_or(0)),
    }
}
