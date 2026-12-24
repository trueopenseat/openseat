//! The account page and connecting to integrations (stage 2b §3).
//!
//! Connecting follows core §18: the browser is sent to the service with a
//! `state` and a PKCE challenge kept in a sealed cookie bound to the
//! sign-in session; the service sends it back; the Hub exchanges the code
//! and reads the external account; and nothing is stored until the user
//! confirms a page that names both accounts (B4). Until then the tokens
//! wait in memory, under a random value in a second cookie.

use super::{Note, SIGNIN_PATH, add_cookie, escape, page_with_targets, redirect, status_of};
use crate::api::{Ctx, cookie_value, session_cookie};
use crate::safeguards::Asked;
use crate::state::App;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_auth::session::CookieKind;
use openseat_store::model;
use openseat_store::repo::IntegrationRepo;
use openseat_types::api::encode_segment;
use openseat_types::api::integrations::{ACCOUNT_PAGE_PATH, ConnectionState, IntegrationKind};
use openseat_types::event::{Event, EventSink};
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::sync::Arc;

pub const ACCOUNT_ROUTE: &str = ACCOUNT_PAGE_PATH;
pub const CONNECT_ROUTE: &str = "/auth/integrations/{name}/connect";
pub const CALLBACK_ROUTE: &str = "/auth/integrations/{name}/callback";
pub const CONFIRM_ROUTE: &str = "/auth/integrations/{name}/confirm";
pub const DECLINE_ROUTE: &str = "/auth/integrations/{name}/decline";
pub const DISCONNECT_ROUTE: &str = "/auth/integrations/{name}/disconnect";
/// Switching all mail from the Hub off or on (stage 3a, C11).
pub const MAIL_ROUTE: &str = "/auth/account/mail/{switch}";

fn action(name: &str, what: &str) -> String {
    format!("/auth/integrations/{}/{what}", encode_segment(name))
}

pub async fn signed_in(app: &App, ctx: &Ctx, headers: &HeaderMap) -> Option<Principal> {
    let value = session_cookie(app, headers, ctx.https)?;
    app.auth
        .authenticate_session(value, Some(ctx.client))
        .await
        .ok()
        .filter(|p| p.session.is_some())
}

fn to_sign_in() -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(ACCOUNT_PAGE_PATH)),
    )
}

fn session_of(p: &Principal) -> String {
    p.session.map(|s| s.to_string()).unwrap_or_default()
}

/// A page with the exact policy of stage 2b §3.
fn plain_page(
    app: &App,
    ctx: &Ctx,
    status: StatusCode,
    title: &str,
    note: Note<'_>,
    body: &str,
) -> Response {
    page_with_targets(app, ctx, status, title, note, body, &[])
}

fn error_page(app: &App, ctx: &Ctx, error: &Error) -> Response {
    let body =
        format!("<p><a class=\"choice\" href=\"{ACCOUNT_PAGE_PATH}\">Back to your account</a></p>");
    plain_page(
        app,
        ctx,
        status_of(error.code),
        "Not connected",
        Note::Error(&error.message),
        &body,
    )
}

async fn integration(app: &App, name: &str) -> Result<model::Integration, Error> {
    match app.store.integration_by_name(name).await {
        Ok(Some(i)) => Ok(i),
        Ok(None) => Err(Error::new(
            ErrorCode::IntegrationNotFound,
            format!("There is no integration named `{name}`."),
        )),
        Err(e) => Err(e.into()),
    }
}

fn state_text(state: ConnectionState) -> &'static str {
    match state {
        ConnectionState::Ok => "connected",
        ConnectionState::ReconnectNeeded => {
            "connect again: the administrator changed what this integration asks for"
        }
        ConnectionState::Broken => "connect again: the service no longer accepts the connection",
    }
}

pub async fn show(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let integrations = match app.store.list_integrations().await {
        Ok(list) => list,
        Err(e) => return error_page(&app, &ctx, &e.into()),
    };
    let mut targets = Vec::new();
    let mut body = format!(
        "<p>Signed in as <strong>{}</strong>.</p>",
        escape(&p.user.name)
    );
    body.push_str(&super::signin::dashboard_link(&app, &p));
    let mut any = false;
    for i in integrations
        .iter()
        .filter(|i| i.kind == IntegrationKind::User)
    {
        any = true;
        if let Ok(service) = app.integrations.service(i) {
            targets.push(service.authorize_origin());
        }
        let connection = app.store.connection(p.user.id, i.id).await.ok().flatten();
        body.push_str(&format!("<section><h2>{}</h2>", escape(&i.display_name)));
        match &connection {
            Some(c) => {
                body.push_str(&format!(
                    "<dl><dt>Account</dt><dd>{}</dd><dt>Scopes granted</dt><dd>{}</dd>\
                     <dt>State</dt><dd>{}</dd></dl>",
                    escape(
                        &c.account_name
                            .chars()
                            .take(openseat_integrations::SHOWN_NAME_LEN)
                            .collect::<String>()
                    ),
                    escape(&c.granted_scopes.join(" ")),
                    state_text(c.state),
                ));
                body.push_str(&format!(
                    "<form method=\"post\" action=\"{}\"><button type=\"submit\" class=\"deny\">\
                     Disconnect</button></form>",
                    action(&i.name, "disconnect")
                ));
                if c.state != ConnectionState::Ok {
                    body.push_str(&connect_form(&i.name, "Connect again"));
                }
            }
            None => {
                body.push_str("<p class=\"state\">Not connected.</p>");
                body.push_str(&connect_form(&i.name, "Connect"));
            }
        }
        body.push_str("</section>");
    }
    if !any {
        body.push_str("<p>This Hub has no integrations to connect to.</p>");
    }
    body.push_str(&super::consent::grants_section(&app, p.user.id).await);
    body.push_str(&mail_section(&p.user));
    body.push_str(&super::connect_tokens::section(&app, &p).await);
    body.push_str(&format!(
        "<section><h2>Password, tokens and sessions</h2>\
         <p><a class=\"choice\" href=\"{}\">Change your password</a> \
         <a class=\"choice\" href=\"{}\">Your API tokens</a> <a class=\"choice\" href=\"/auth/account/sessions\">Your sessions</a></p></section>",
        super::password::PASSWORD_ROUTE,
        super::tokens::TOKENS_ROUTE,
    ));
    targets.sort();
    targets.dedup();
    page_with_targets(
        &app,
        &ctx,
        StatusCode::OK,
        "Your account",
        Note::None,
        &body,
        &targets,
    )
}

/// The user's own switch for all mail from the Hub.
fn mail_section(user: &model::User) -> String {
    let (state, switch, label) = if user.mail_off {
        ("The Hub sends you no mail.", "on", "Turn mail on")
    } else {
        (
            "The Hub mails you about the runs of spaces whose mail settings name you.",
            "off",
            "Turn all mail off",
        )
    };
    format!(
        "<section><h2>Mail</h2><p class=\"state\">{state}</p>\
         <form method=\"post\" action=\"/auth/account/mail/{switch}\">\
         <button type=\"submit\">{label}</button></form></section>"
    )
}

/// Sets the switch. Also `openseat account mail off|on`.
pub async fn mail(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(switch): Path<String>,
) -> Response {
    use openseat_store::repo::MailRepo;
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let off = match switch.as_str() {
        "off" => true,
        "on" => false,
        _ => {
            let error = Error::new(ErrorCode::RequestNotFound, "There is no such page.");
            return error_page(&app, &ctx, &error);
        }
    };
    match app.store.set_mail_off(p.user.id, off, app.now()).await {
        Ok(_) => redirect(StatusCode::SEE_OTHER, ACCOUNT_PAGE_PATH),
        Err(e) => error_page(&app, &ctx, &e.into()),
    }
}

fn connect_form(name: &str, label: &str) -> String {
    connect_form_then(name, label, None)
}

/// A connect button whose flow ends at `next`, a space's connect page.
pub fn connect_form_then(name: &str, label: &str, next: Option<&str>) -> String {
    format!(
        "<form method=\"post\" action=\"{}\"><button type=\"submit\">{label}</button></form>",
        escape(&with_next(action(name, "connect"), next))
    )
}

#[derive(Deserialize, Default)]
pub struct NextQuery {
    next: Option<String>,
}

/// The connect page of a space to return to, if `next` is one.
pub fn next_page(next: Option<&str>) -> Option<&str> {
    next.filter(|n| {
        n.starts_with(super::consent::CONNECT_ROUTE)
            && n[super::consent::CONNECT_ROUTE.len()..].starts_with('?')
            && openseat_types::api::hub_socket::return_path_problem(n).is_none()
    })
}

fn with_next(path: String, next: Option<&str>) -> String {
    match next_page(next) {
        Some(next) => format!("{path}?next={}", encode_segment(next)),
        None => path,
    }
}

pub async fn connect(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<NextQuery>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    // C67: no connection is started that could not be stored.
    if let Err(e) = app.refuse_unprotected(None, Asked::Connection) {
        return error_page(&app, &ctx, &e);
    }
    let i = match integration(&app, &name).await {
        Ok(i) => i,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let (url, mut flow) = match app.integrations.start(&i, &session_of(&p), app.now()) {
        Ok(started) => started,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    flow.next = next_page(query.next.as_deref()).map(str::to_owned);
    let Some(sealed) = app.integrations.seal_flow(&flow) else {
        return error_page(
            &app,
            &ctx,
            &Error::new(
                ErrorCode::StorageDatabaseUnavailable,
                "The connection cannot be started.",
            ),
        );
    };
    app.events.record(
        Event::new("connection.started", app.now())
            .actor(p.user.id, Some(ctx.client))
            .detail(serde_json::json!({ "integration": i.name })),
    );
    let mut response = redirect(StatusCode::SEE_OTHER, &url);
    add_cookie(
        &mut response,
        app.auth
            .cookies()
            .set(CookieKind::Connect, &sealed, ctx.https),
    );
    response
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn callback(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let clear_flow = app.auth.cookies().clear(CookieKind::Connect, ctx.https);
    // C67: the code is not exchanged for tokens that could not be stored.
    if let Err(e) = app.refuse_unprotected(None, Asked::Connection) {
        let mut response = error_page(&app, &ctx, &e);
        add_cookie(&mut response, clear_flow);
        return response;
    }
    let i = match integration(&app, &name).await {
        Ok(i) => i,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let flow = cookie_value(&app, &headers, CookieKind::Connect, ctx.https)
        .and_then(|v| app.integrations.open_flow(v));
    if query.error.is_some() && query.code.is_none() {
        let mut response = error_page(
            &app,
            &ctx,
            &Error::new(
                ErrorCode::AuthProviderError,
                format!(
                    "{} did not give access, so nothing was connected.",
                    i.display_name
                ),
            ),
        );
        add_cookie(&mut response, clear_flow);
        return response;
    }
    let result = app
        .integrations
        .callback(
            &i,
            flow.as_ref(),
            &session_of(&p),
            p.user.id,
            query.code.as_deref(),
            query.state.as_deref(),
            app.now(),
        )
        .await;
    let (reference, view) = match result {
        Ok(done) => done,
        Err(e) => {
            let mut response = error_page(&app, &ctx, &e);
            add_cookie(&mut response, clear_flow);
            return response;
        }
    };
    let scopes = if view.scopes.is_empty() {
        "<dd>none</dd>".to_owned()
    } else {
        view.scopes
            .iter()
            .map(|s| format!("<dd>{}</dd>", escape(s)))
            .collect()
    };
    let mut body = format!(
        "<p>Connect these two accounts?</p>\
         <dl><dt>Your account on this Hub</dt><dd>{}</dd>\
         <dt>Your account at {}</dt><dd class=\"claimed\">{}</dd>\
         <dt>What {} granted</dt>{scopes}</dl>",
        escape(&p.user.name),
        escape(&view.display_name),
        escape(&view.account_name),
        escape(&view.display_name),
    );
    if let Some(old) = &view.replaces {
        body.push_str(&format!(
            "<p class=\"note\">This replaces your connection to the account {}.</p>",
            escape(old)
        ));
    }
    body.push_str(
        "<p>Confirm only if you started this connection yourself just now. If someone sent \
         you a link that led here, choose Decline.</p>",
    );
    body.push_str(&format!(
        "<form method=\"post\" action=\"{}\"><button type=\"submit\">Confirm</button></form>\
         <form method=\"post\" action=\"{}\"><button type=\"submit\" class=\"deny\">Decline\
         </button></form>",
        escape(&with_next(
            action(&i.name, "confirm"),
            flow.as_ref().and_then(|f| f.next.as_deref())
        )),
        escape(&with_next(
            action(&i.name, "decline"),
            flow.as_ref().and_then(|f| f.next.as_deref())
        )),
    ));
    let mut response = plain_page(
        &app,
        &ctx,
        StatusCode::OK,
        "Connect an account",
        Note::None,
        &body,
    );
    add_cookie(&mut response, clear_flow);
    add_cookie(
        &mut response,
        app.auth
            .cookies()
            .set(CookieKind::Pending, &reference, ctx.https),
    );
    response
}

async fn finish(
    app: Arc<App>,
    ctx: Ctx,
    headers: HeaderMap,
    name: String,
    confirm: bool,
    next: Option<String>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let clear = app.auth.cookies().clear(CookieKind::Pending, ctx.https);
    let i = match integration(&app, &name).await {
        Ok(i) => i,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let reference = cookie_value(&app, &headers, CookieKind::Pending, ctx.https)
        .unwrap_or("")
        .to_owned();
    let now = app.now();
    let session = session_of(&p);
    // C67: checked again before the connection is stored. The tokens
    // waiting for confirmation are discarded and revoked, as a decline
    // does.
    let refused = if confirm {
        app.refuse_unprotected(None, Asked::Connection).err()
    } else {
        None
    };
    if let Some(e) = refused {
        let _ = app
            .integrations
            .decline(&reference, p.user.id, &session, &i, now)
            .await;
        let mut response = error_page(&app, &ctx, &e);
        add_cookie(&mut response, clear);
        return response;
    }
    let result = if confirm {
        app.integrations
            .confirm(&reference, p.user.id, &session, &i, now)
            .await
            .map(|c| {
                app.events.record(
                    Event::new("connection.created", now)
                        .actor(p.user.id, Some(ctx.client))
                        .detail(serde_json::json!({
                            "integration": i.name,
                            "account": c.account_name,
                            "scopes": c.granted_scopes,
                        })),
                );
            })
    } else {
        app.integrations
            .decline(&reference, p.user.id, &session, &i, now)
            .await
            .map(|()| {
                app.events.record(
                    Event::new("connection.declined", now)
                        .actor(p.user.id, Some(ctx.client))
                        .detail(serde_json::json!({ "integration": i.name })),
                );
            })
    };
    let mut response = match result {
        Ok(()) => redirect(
            StatusCode::SEE_OTHER,
            next_page(next.as_deref()).unwrap_or(ACCOUNT_PAGE_PATH),
        ),
        Err(e) => error_page(&app, &ctx, &e),
    };
    add_cookie(&mut response, clear);
    response
}

pub async fn confirm(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<NextQuery>,
) -> Response {
    finish(app, ctx, headers, name, true, query.next).await
}

pub async fn decline(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<NextQuery>,
) -> Response {
    finish(app, ctx, headers, name, false, query.next).await
}

pub async fn disconnect(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let i = match integration(&app, &name).await {
        Ok(i) => i,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    match app.integrations.disconnect(p.user.id, &i).await {
        Ok(removed) => {
            if removed {
                app.events.record(
                    Event::new("connection.removed", app.now())
                        .actor(p.user.id, Some(ctx.client))
                        .detail(serde_json::json!({ "integration": i.name, "user": p.user.name })),
                );
            }
            redirect(StatusCode::SEE_OTHER, ACCOUNT_PAGE_PATH)
        }
        Err(e) => error_page(&app, &ctx, &e),
    }
}
