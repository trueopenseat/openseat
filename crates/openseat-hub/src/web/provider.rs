//! Sign-in through a provider: `/auth/signin/<id>` sends the browser to
//! the provider, `/auth/callback/<id>` receives it back.

use super::signin::{landing_of, safe_return};
use super::{Note, SIGNIN_PATH, add_cookie, escape, page, redirect, status_of};
use crate::api::{Ctx, cookie_value, session_cookie};
use crate::state::App;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::accounts::{Callback, CallbackOutcome};
use openseat_auth::session::CookieKind;
use openseat_types::api::encode_segment;
use openseat_types::{Error, Fault};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Default, Deserialize)]
pub struct BeginQuery {
    #[serde(default, rename = "return")]
    return_to: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Neither the provider's address nor the code in the callback's address
/// may be stored by a cache or travel on in a referrer.
pub(super) fn private(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
}

/// The page of a sign-in that did not succeed. It shows the error's code,
/// so that the person can tell an administrator what happened, and the
/// Hub's log says why: a wrong client secret, for one, shows nowhere else.
pub fn failed(app: &App, ctx: &Ctx, error: &Error, return_to: &str) -> Response {
    let code = error.code.as_str();
    if error.code.fault() == Fault::Operator {
        tracing::warn!(code, client = %ctx.client, "a sign-in through a provider failed: {}", error.message);
    } else {
        tracing::info!(code, client = %ctx.client, "a sign-in through a provider was refused: {}", error.message);
    }
    let body = format!(
        "<p>Code: <code>{}</code></p>\
         <a class=\"choice\" href=\"{SIGNIN_PATH}?return={}\">Back to the sign-in page</a>",
        escape(error.code.as_str()),
        encode_segment(return_to)
    );
    page(
        app,
        ctx,
        status_of(error.code),
        "Sign-in failed",
        Note::Error(&error.message),
        &body,
    )
}

pub async fn begin(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    Path(id): Path<String>,
    Query(query): Query<BeginQuery>,
) -> Response {
    // Only a path on this host; the content-session flow of a space is
    // one, at `/auth/authorize`.
    let return_to = safe_return(query.return_to.as_deref().unwrap_or("/"));
    let start = match app
        .auth
        .begin_provider_sign_in(&id, &return_to, ctx.client)
        .await
    {
        Ok(start) => start,
        Err(error) => return failed(&app, &ctx, &error, &return_to),
    };
    let Some(cookie) = app.auth.cookies().start(&start, ctx.https) else {
        return page(
            &app,
            &ctx,
            StatusCode::BAD_REQUEST,
            "Sign in",
            Note::Error(
                "This Hub was reached over plain HTTP, where it sets no cookies. Use its https \
                 address.",
            ),
            "",
        );
    };
    let mut response = redirect(StatusCode::FOUND, &start.redirect);
    add_cookie(&mut response, Some(cookie));
    private(&mut response);
    response
}

pub async fn callback(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let cookies = app.auth.cookies();
    let outcome = app
        .auth
        .finish_provider_sign_in(Callback {
            provider_id: &id,
            flow_cookie: cookie_value(&app, &headers, CookieKind::Flow, ctx.https),
            state: query.state.as_deref(),
            code: query.code.as_deref(),
            error: query.error.as_deref(),
            session: session_cookie(&app, &headers, ctx.https),
            client_addr: ctx.client,
        })
        .await;
    if let Some(metrics) = &app.metrics {
        let result = outcome.as_ref().map(|_| ()).map_err(|e| e.code);
        metrics.sign_in_attempt(&id, super::saml::outcome(result));
    }
    let mut response = match outcome {
        Ok(CallbackOutcome::SignedIn { sign_in, return_to }) => {
            match cookies.set(CookieKind::Session, &sign_in.value, ctx.https) {
                Some(cookie) => {
                    let to = landing_of(&app, sign_in.user.id, &safe_return(&return_to)).await;
                    let mut response = redirect(StatusCode::SEE_OTHER, &to);
                    add_cookie(&mut response, Some(cookie));
                    response
                }
                None => {
                    // No cookie may be set on this request; the session
                    // is of no use to anyone.
                    let _ = app.auth.sign_out(sign_in.session.id).await;
                    page(
                        &app,
                        &ctx,
                        StatusCode::BAD_REQUEST,
                        "Sign in",
                        Note::Error(
                            "This Hub was reached over plain HTTP, where it sets no cookies. \
                             Use its https address.",
                        ),
                        "",
                    )
                }
            }
        }
        Ok(CallbackOutcome::DeviceApproved(approved)) => {
            super::device::approved(&app, &ctx, &approved)
        }
        // The sign-in again was for one review: back to its page, where the
        // proof is read (D3a4).
        Ok(CallbackOutcome::ReviewProved { review }) => redirect(
            StatusCode::SEE_OTHER,
            &crate::api::reviews::page_path(&review),
        ),
        // The sign-in again was for the dashboard's reads of an
        // administrator: the proof is on the session, and the exchange of
        // the dashboard's code goes on (D4a).
        Ok(CallbackOutcome::DashboardProved { return_to }) => {
            redirect(StatusCode::SEE_OTHER, &safe_return(&return_to))
        }
        Err(error) => failed(&app, &ctx, &error, "/"),
    };
    // The flow is over, however it ended: its cookie works once.
    add_cookie(&mut response, cookies.clear(CookieKind::Flow, ctx.https));
    private(&mut response);
    response
}
