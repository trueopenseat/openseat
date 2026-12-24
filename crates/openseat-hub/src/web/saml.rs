//! The addresses of a SAML provider on the Hub host (stage 3c, §1.2):
//! `POST /auth/saml/<id>/acs`, where the provider's page posts its
//! response, and `GET /auth/saml/<id>/metadata`, the Hub's metadata for
//! the operator to register. Both answer `404` for an id that is not a
//! configured `saml` provider.

use super::provider::private;
use super::signin::{landing_of, safe_return};
use super::{Note, SIGNIN_PATH, add_cookie, escape, page, redirect, status_of};
use crate::api::{Ctx, session_cookie};
use crate::state::App;
use axum::extract::{Form, FromRequest, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::accounts::CallbackOutcome;
use openseat_auth::saml_flow::{AcsPost, refusal_reason};
use openseat_auth::session::CookieKind;
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::sync::Arc;

/// The assertion consumer address: `/auth/saml/<id>/acs`.
pub const ACS_ROUTE: &str = "/auth/saml/{id}/acs";
/// The Hub's metadata as a service provider: `/auth/saml/<id>/metadata`.
/// It is also the Hub's entity id.
pub const METADATA_ROUTE: &str = "/auth/saml/{id}/metadata";
/// The largest body posted to the assertion consumer address.
pub const MAX_ACS_BODY: usize = 256 * 1024;

/// The form the provider's page posts. Both fields may be missing; the
/// checks then refuse the post as they refuse any other.
#[derive(Default, Deserialize)]
pub struct AcsForm {
    #[serde(default, rename = "SAMLResponse")]
    saml_response: String,
    #[serde(default, rename = "RelayState")]
    relay_state: String,
}

fn not_found(app: &App, ctx: &Ctx) -> Response {
    page(
        app,
        ctx,
        StatusCode::NOT_FOUND,
        "Not found",
        Note::Error("This Hub has no SAML sign-in provider with that id."),
        "",
    )
}

/// The page of a refused post. It says only that the sign-in failed; the
/// Hub's log says why.
fn refused_page(app: &App, ctx: &Ctx, error: &Error) -> Response {
    let body = format!(
        "<p>Code: <code>{}</code></p>\
         <a class=\"choice\" href=\"{SIGNIN_PATH}\">Back to the sign-in page</a>",
        escape(error.code.as_str())
    );
    let mut response = page(
        app,
        ctx,
        status_of(error.code),
        "Sign-in failed",
        Note::Error(&error.message),
        &body,
    );
    if let Some(seconds) = error
        .detail
        .as_ref()
        .and_then(|d| d.get("retry_after_seconds"))
        .and_then(serde_json::Value::as_u64)
        && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// The outcome of a sign-in for `openseat.sign_in.attempts`; host
/// accounts record theirs in the auth crate by the same rule.
pub fn outcome(result: Result<(), ErrorCode>) -> &'static str {
    openseat_auth::sign_in_outcome(result)
}

pub async fn acs(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    // Before the body is read: an id that is no SAML provider's costs
    // nothing more.
    if !app.auth.is_saml_provider(&id) {
        return not_found(&app, &ctx);
    }
    let form = match Form::<AcsForm>::from_request(request, &()).await {
        Ok(Form(form)) => form,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            let error = Error::new(
                ErrorCode::RequestTooLarge,
                "The response is larger than the Hub takes (256 KiB).",
            );
            tracing::info!(provider = %id, client = %ctx.client, "a SAML response was refused: the body is too large");
            if let Some(metrics) = &app.metrics {
                metrics.sign_in_attempt(&id, "refused");
                metrics.saml_refusal(&id, "too_large");
            }
            return refused_page(&app, &ctx, &error);
        }
        // Not a form: the checks refuse what is missing.
        Err(_) => AcsForm::default(),
    };
    let cookie_header = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join("; ");
    let outcome_of = app
        .auth
        .finish_saml_sign_in(AcsPost {
            provider_id: &id,
            saml_response: form.saml_response.as_bytes(),
            relay_state: &form.relay_state,
            cookie_header: &cookie_header,
            https: ctx.https,
            session: session_cookie(&app, &headers, ctx.https),
            client_addr: ctx.client,
        })
        .await;
    let cookies = app.auth.cookies();
    let mut response = match outcome_of {
        Ok(CallbackOutcome::SignedIn { sign_in, return_to }) => {
            if let Some(metrics) = &app.metrics {
                metrics.sign_in_attempt(&id, outcome(Ok(())));
            }
            match cookies.set(CookieKind::Session, &sign_in.value, ctx.https) {
                Some(cookie) => {
                    let to = landing_of(&app, sign_in.user.id, &safe_return(&return_to)).await;
                    let mut response = redirect(StatusCode::SEE_OTHER, &to);
                    add_cookie(&mut response, Some(cookie));
                    response
                }
                None => {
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
        Err(error) => {
            if let Some(metrics) = &app.metrics {
                metrics.sign_in_attempt(&id, outcome(Err(error.code)));
                if let Some(reason) = refusal_reason(&error) {
                    metrics.saml_refusal(&id, reason);
                }
            }
            // The reason, from a fixed list; never the response.
            match refusal_reason(&error) {
                Some("library_panic") => {
                    tracing::error!(provider = %id, client = %ctx.client, "a SAML response was refused: the SAML library panicked");
                }
                Some(reason) => {
                    tracing::info!(provider = %id, client = %ctx.client, reason, "a SAML response was refused");
                }
                None => {
                    tracing::info!(provider = %id, client = %ctx.client, code = error.code.as_str(), "a sign-in through a SAML provider failed: {}", error.message);
                }
            }
            // Nothing is cleared: a junk post from another site must not
            // end a sign-in in progress.
            return refused_page(&app, &ctx, &error);
        }
    };
    // The sign-in is over: its row is gone, and its cookie goes too.
    add_cookie(
        &mut response,
        cookies.clear_saml(&form.relay_state, ctx.https),
    );
    private(&mut response);
    response
}

pub async fn metadata(State(app): State<Arc<App>>, ctx: Ctx, Path(id): Path<String>) -> Response {
    match app.auth.saml_sp_metadata(&id) {
        None => not_found(&app, &ctx),
        Some(Ok(xml)) => {
            let mut response = Response::new(axum::body::Body::from(xml));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/samlmetadata+xml"),
            );
            response
        }
        Some(Err(why)) => {
            tracing::warn!(provider = %id, "the Hub's SAML metadata could not be made: {why}");
            let error = Error::new(
                ErrorCode::AuthProviderMisconfigured,
                "The Hub's metadata for this provider could not be made. The operator finds the \
                 reason in the Hub's log.",
            );
            refused_page(&app, &ctx, &error)
        }
    }
}
