//! `/auth/dashboard`: the Hub host's step of the dashboard's token
//! exchange (design `dashboard.md`, §4, step 2).
//!
//! The dashboard sends the browser here with the digest of a secret it
//! keeps in memory and a `state` of its own. For a browser that holds a
//! sign-in session the Hub answers with a redirect back to the dashboard's
//! address and a one-time code, good for a minute; for any other it sends
//! the browser to sign in and back here. The code travels in the
//! fragment of the address, which no server sees and no referrer carries.
//! The Hub redirects to the dashboard's configured address and to no other:
//! nothing in the request names where the code goes.

use super::account::signed_in;
use super::{Note, SIGNIN_PATH, add_cookie, escape, page, page_with_targets, redirect, status_of};
use crate::api::{Ctx, HostTransport, session_cookie};
use crate::state::App;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::dashboard::DashboardAuthorized;
use openseat_auth::proof::FreshWay;
use openseat_types::api::encode_segment;
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::sync::Arc;
use zeroize::Zeroize;

pub const DASHBOARD_PATH: &str = "/auth/dashboard";
/// The page where an administrator proves who they are again, for the
/// dashboard's reads of users and groups (design `dashboard.md`, §4, C7).
pub const FRESH_PATH: &str = "/auth/dashboard/fresh";

/// The most bytes of the dashboard's `state`.
const STATE_MAX: usize = 128;

#[derive(Debug, Deserialize)]
pub struct DashboardQuery {
    #[serde(default)]
    challenge: String,
    #[serde(default)]
    state: String,
}

/// A `state` is passed back unchanged: letters, digits and `-._~` only.
fn is_state(state: &str) -> bool {
    state.len() <= STATE_MAX
        && state
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

pub async fn authorize(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Query(query): Query<DashboardQuery>,
) -> Response {
    let refuse = |status: StatusCode, message: &str| {
        page(
            &app,
            &ctx,
            status,
            "This link does not work",
            Note::Error(message),
            "",
        )
    };
    let Some(target) = crate::dashboard::origin(&app.config) else {
        return refuse(
            StatusCode::NOT_FOUND,
            "This Hub has no dashboard. Ask its operator.",
        );
    };
    if !is_state(&query.state) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "The link is not valid. Open the dashboard again.",
        );
    }
    let session = session_cookie(&app, &headers, ctx.https);
    match app
        .auth
        .authorize_dashboard(session, &query.challenge)
        .await
    {
        Ok(DashboardAuthorized::Code(code)) => {
            let mut response = redirect(
                StatusCode::FOUND,
                &format!("{target}/#code={code}&state={}", query.state),
            );
            response.headers_mut().insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(DashboardAuthorized::SignInRequired) => {
            // Back here after signing in, with the same challenge and state.
            let back = format!(
                "{DASHBOARD_PATH}?challenge={}&state={}",
                encode_segment(&query.challenge),
                encode_segment(&query.state)
            );
            redirect(
                StatusCode::FOUND,
                &format!("{SIGNIN_PATH}?return={}", encode_segment(&back)),
            )
        }
        Err(error) => refuse(
            error
                .code
                .http_status()
                .and_then(|s| StatusCode::from_u16(s).ok())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &error.message,
        ),
    }
}

/// The length of a challenge: a digest in base64url without padding.
const CHALLENGE_LEN: usize = 43;

fn is_challenge(challenge: &str) -> bool {
    challenge.len() == CHALLENGE_LEN
        && challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// A page of the fresh sign-in. The browser is sent on to the dashboard
/// after it, and a form's policy applies to the redirects that follow it, so
/// the dashboard's address is a target.
fn fresh_page(app: &App, ctx: &Ctx, status: StatusCode, note: Note<'_>, body: &str) -> Response {
    let targets: Vec<String> = crate::dashboard::origin(&app.config).into_iter().collect();
    page_with_targets(app, ctx, status, "Sign in again", note, body, &targets)
}

/// Where the exchange goes on, with the same challenge and state.
fn exchange_address(challenge: &str, state: &str) -> String {
    format!(
        "{DASHBOARD_PATH}?challenge={}&state={}",
        encode_segment(challenge),
        encode_segment(state)
    )
}

/// The page itself, as a return address of the sign-in page.
fn fresh_address(challenge: &str, state: &str) -> String {
    format!(
        "{FRESH_PATH}?challenge={}&state={}",
        encode_segment(challenge),
        encode_segment(state)
    )
}

fn hidden(challenge: &str, state: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"challenge\" value=\"{}\">\
         <input type=\"hidden\" name=\"state\" value=\"{}\">",
        escape(challenge),
        escape(state)
    )
}

/// What the page asks, by how the account proves who it is (DB-18).
fn fresh_form(way: &FreshWay, challenge: &str, state: &str) -> String {
    let fields = hidden(challenge, state);
    let intro = "<p>The dashboard shows users and groups to an administrator only after they \
                 have proved who they are, within the last fifteen minutes. You stay signed in, \
                 and your other tabs go on.</p>";
    let password = |what: &str| {
        format!(
            "{intro}<form method=\"post\" action=\"{FRESH_PATH}\">{fields}\
             <label for=\"password\">Type {what} again</label>\
             <input id=\"password\" name=\"password\" type=\"password\" \
             autocomplete=\"current-password\" required autofocus>\
             <button type=\"submit\">Sign in again</button></form>"
        )
    };
    match way {
        FreshWay::Password => password("your password"),
        FreshWay::HostPassword(_) => password("the password of your host account"),
        FreshWay::Provider(name) => format!(
            "{intro}<form method=\"post\" action=\"{FRESH_PATH}\">{fields}\
             <p>You sign in again at {}, and come back to the dashboard.</p>\
             <button type=\"submit\">Sign in again at my provider</button></form>",
            escape(name)
        ),
        FreshWay::Cannot => String::new(),
    }
}

/// What the person who reaches the page may do: the dashboard is on, the
/// browser has a session, and its person is an administrator. An answer is
/// the page to show instead.
async fn fresh_person(
    app: &App,
    ctx: &Ctx,
    headers: &HeaderMap,
    challenge: &str,
    state: &str,
) -> Result<openseat_auth::Principal, Response> {
    if crate::dashboard::origin(&app.config).is_none() {
        return Err(page(
            app,
            ctx,
            StatusCode::NOT_FOUND,
            "This link does not work",
            Note::Error("This Hub has no dashboard. Ask its operator."),
            "",
        ));
    }
    if !is_state(state) || !is_challenge(challenge) {
        return Err(page(
            app,
            ctx,
            StatusCode::BAD_REQUEST,
            "This link does not work",
            Note::Error("The link is not valid. Open the dashboard again."),
            "",
        ));
    }
    let Some(p) = signed_in(app, ctx, headers).await else {
        return Err(redirect(
            StatusCode::SEE_OTHER,
            &format!(
                "{SIGNIN_PATH}?return={}",
                encode_segment(&fresh_address(challenge, state))
            ),
        ));
    };
    // Only an account that holds more than its own access has anything to
    // prove here (an administrator, or one with a role that reaches every
    // space or the server): the proof opens nothing for anyone else.
    if !openseat_auth::access::beyond_limited(&p.subject()) {
        return Err(fresh_page(
            app,
            ctx,
            StatusCode::FORBIDDEN,
            Note::Error(
                "Only an account with more than its own access signs in again for the dashboard's administration.",
            ),
            "",
        ));
    }
    Ok(p)
}

/// The words of an account that cannot prove a fresh sign-in on a page
/// (DB-18): the command line's command, and no way on to the provider.
fn cannot(app: &App, ctx: &Ctx, error: &Error) -> Response {
    fresh_page(
        app,
        ctx,
        status_of(error.code),
        Note::Error(&error.message),
        "",
    )
}

#[derive(Debug, Deserialize)]
pub struct FreshQuery {
    #[serde(default)]
    challenge: String,
    #[serde(default)]
    state: String,
}

/// `GET /auth/dashboard/fresh`: the page that asks an administrator to prove
/// who they are again. An administrator who did within fifteen minutes goes
/// straight on. The session stays: it is the one the dashboard's tokens are
/// bound to, so every tab goes on.
pub async fn fresh(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    HostTransport(transport): HostTransport,
    headers: HeaderMap,
    Query(query): Query<FreshQuery>,
) -> Response {
    let p = match fresh_person(&app, &ctx, &headers, &query.challenge, &query.state).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    if p.has_fresh_session_sign_in(app.auth.now()) {
        return redirect(
            StatusCode::SEE_OTHER,
            &exchange_address(&query.challenge, &query.state),
        );
    }
    let way = match app
        .auth
        .check_can_prove_for_dashboard(&p.user, transport)
        .await
    {
        Ok(way) => way,
        Err(e) => return cannot(&app, &ctx, &e),
    };
    fresh_page(
        &app,
        &ctx,
        StatusCode::OK,
        Note::None,
        &fresh_form(&way, &query.challenge, &query.state),
    )
}

/// What the form of the page sends.
#[derive(Deserialize, Default)]
pub struct FreshForm {
    #[serde(default)]
    challenge: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    password: String,
}

impl Drop for FreshForm {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

/// `POST /auth/dashboard/fresh`: the proof. By password, the Hub checks it
/// and records it on the session; by a provider, the person is sent to sign
/// in again there and the proof is recorded when they come back. Then the
/// browser goes on with the exchange of the dashboard's code.
pub async fn fresh_submit(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    HostTransport(transport): HostTransport,
    headers: HeaderMap,
    Form(form): Form<FreshForm>,
) -> Response {
    let p = match fresh_person(&app, &ctx, &headers, &form.challenge, &form.state).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    let on = exchange_address(&form.challenge, &form.state);
    let way = match app
        .auth
        .check_can_prove_for_dashboard(&p.user, transport)
        .await
    {
        Ok(way) => way,
        Err(e) => return cannot(&app, &ctx, &e),
    };
    let again = |status: StatusCode, e: &Error| {
        fresh_page(
            &app,
            &ctx,
            status,
            Note::Error(&e.message),
            &fresh_form(&way, &form.challenge, &form.state),
        )
    };
    match &way {
        FreshWay::Password | FreshWay::HostPassword(_) => {
            let password = (!form.password.is_empty()).then_some(form.password.as_str());
            match app
                .auth
                .prove_dashboard_sign_in(&p, password, ctx.client, transport)
                .await
            {
                Ok(()) => redirect(StatusCode::SEE_OTHER, &on),
                Err(e) => again(status_of(e.code), &e),
            }
        }
        FreshWay::Provider(_) => {
            let Some(session) = p.session else {
                return redirect(StatusCode::SEE_OTHER, SIGNIN_PATH);
            };
            let start = match app
                .auth
                .begin_dashboard_reauthentication(&p.user, session, &on, ctx.client)
                .await
            {
                Ok(start) => start,
                Err(e) => return again(status_of(e.code), &e),
            };
            let Some(cookie) = app.auth.cookies().start(&start, ctx.https) else {
                let e = Error::new(
                    ErrorCode::RequestInvalid,
                    "This Hub was reached over plain HTTP, where it sets no cookies. Use its \
                     https address.",
                );
                return again(status_of(e.code), &e);
            };
            // A page with a link, since a browser applies a form's policy to
            // the redirects that follow it.
            let body = format!(
                "<p>Sign in again at your provider; you come back to the dashboard.</p>\
                 <a class=\"choice\" href=\"{}\">Continue to sign in again</a>",
                escape(&start.redirect)
            );
            let mut response = fresh_page(&app, &ctx, StatusCode::OK, Note::None, &body);
            add_cookie(&mut response, Some(cookie));
            response
        }
        FreshWay::Cannot => cannot(
            &app,
            &ctx,
            &openseat_auth::proof::cannot_prove_for_dashboard_words(),
        ),
    }
}
