//! The account page's tokens for Posit Connect's clients (stage 3b §7):
//! the list, a form that creates one, and a revoke button per token.
//!
//! The page has only a sign-in session, which the API's check of a recent
//! sign-in refuses on purpose. Creating a token here needs a session whose
//! person signed in within the last 15 minutes (C30); an older one is sent
//! to sign in again and comes back to the form. The forms are protected
//! as the page's others are: the Hub host refuses a `POST` with a cookie
//! whose `Origin` is not its own.

use super::account::signed_in;
use super::{Note, SIGNIN_PATH, escape, page, redirect};
use crate::api::Ctx;
use crate::state::App;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_auth::token::NewToken;
use openseat_types::api::encode_segment;
use openseat_types::api::integrations::ACCOUNT_PAGE_PATH;
use openseat_types::api::tokens::{TokenForm, TokenScope};
use openseat_types::id::{SpaceName, TokenId};
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::sync::Arc;

/// The form that creates a token.
pub const NEW_ROUTE: &str = "/auth/account/connect-tokens/new";
/// Where the form is sent.
pub const CREATE_ROUTE: &str = "/auth/account/connect-tokens";
/// Revoking one token.
pub const REVOKE_ROUTE: &str = "/auth/account/connect-tokens/{id}/revoke";

const DAY_MS: i64 = 24 * 3600 * 1000;

/// The expiries the form offers, in days.
const EXPIRIES: [u32; 3] = [30, 90, 365];

/// The section of the account page; empty while the extension is off.
pub async fn section(app: &App, p: &Principal) -> String {
    if !app.config.extensions.connect.enabled {
        return String::new();
    }
    let mut out = String::from(
        "<section><h2>Tokens for Posit Connect's clients</h2>\
         <p>RStudio, Positron and <code>rsconnect-python</code> publish to this Hub with one of \
         these tokens as their API key. A token can only publish through them.</p>",
    );
    let tokens = app.auth.list_tokens(p, None).await.unwrap_or_default();
    let mut any = false;
    for token in tokens.iter().filter(|t| t.form == TokenForm::Connect) {
        any = true;
        let expires = openseat_types::api::Timestamp::from_millis(token.expires_at);
        out.push_str(&format!(
            "<dl><dt>Label</dt><dd>{}</dd><dt>Scopes</dt><dd>{}</dd><dt>Expires</dt><dd>{}</dd>\
             </dl><form method=\"post\" action=\"/auth/account/connect-tokens/{}/revoke\">\
             <button type=\"submit\" class=\"deny\">Revoke</button></form>",
            escape(&token.label),
            escape(&token.scopes.join(" ")),
            escape(&expires.to_string()),
            token.id,
        ));
    }
    if !any {
        out.push_str("<p class=\"state\">You have none.</p>");
    }
    out.push_str(&format!(
        "<p><a class=\"choice\" href=\"{NEW_ROUTE}\">Create a token</a></p></section>"
    ));
    out
}

/// The sign-in page, which comes back to the form.
fn sign_in_again() -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(NEW_ROUTE)),
    )
}

fn back() -> String {
    format!("<p><a class=\"choice\" href=\"{ACCOUNT_PAGE_PATH}\">Back to your account</a></p>")
}

fn disabled(app: &App, ctx: &Ctx) -> Response {
    let error = Error::new(
        ErrorCode::ConnectDisabled,
        "This Hub does not take Posit Connect's clients.",
    );
    error_page(app, ctx, &error)
}

fn error_page(app: &App, ctx: &Ctx, error: &Error) -> Response {
    page(
        app,
        ctx,
        super::status_of(error.code),
        "Token not created",
        Note::Error(&error.message),
        &back(),
    )
}

fn form_body() -> String {
    let options: String = EXPIRIES
        .iter()
        .map(|d| {
            let selected = if *d == 90 { " selected" } else { "" };
            format!("<option value=\"{d}\"{selected}>{d} days</option>")
        })
        .collect();
    format!(
        "<form method=\"post\" action=\"{CREATE_ROUTE}\">\
         <label for=\"label\">Label</label>\
         <input id=\"label\" name=\"label\" required maxlength=\"200\" autofocus>\
         <label for=\"expires\">Expires after</label>\
         <select id=\"expires\" name=\"expires\">{options}</select>\
         <label for=\"space\">Only for the space (optional)</label>\
         <input id=\"space\" name=\"space\">\
         <button type=\"submit\">Create</button></form>{}",
        back()
    )
}

/// The form. A session signed in more than 15 minutes ago signs in again
/// first.
pub async fn new(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return sign_in_again();
    };
    if !app.config.extensions.connect.enabled {
        return disabled(&app, &ctx);
    }
    if p.require_recent_session_sign_in(app.auth.now()).is_err() {
        return sign_in_again();
    }
    page(
        &app,
        &ctx,
        StatusCode::OK,
        "A token for Posit Connect's clients",
        Note::None,
        &form_body(),
    )
}

#[derive(Deserialize)]
pub struct CreateForm {
    label: String,
    expires: u32,
    #[serde(default)]
    space: String,
}

pub async fn create(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return sign_in_again();
    };
    if !app.config.extensions.connect.enabled {
        return disabled(&app, &ctx);
    }
    if !EXPIRIES.contains(&form.expires) {
        let error = Error::new(
            ErrorCode::RequestInvalid,
            "Choose one of the expiries offered.",
        );
        return error_page(&app, &ctx, &error);
    }
    let space = form.space.trim();
    let scopes = if space.is_empty() {
        vec![TokenScope::Deploy { space: None }]
    } else {
        let Ok(name) = space.parse::<SpaceName>() else {
            let error = Error::new(ErrorCode::RequestInvalid, "That is not a space's name.");
            return error_page(&app, &ctx, &error);
        };
        vec![TokenScope::Read, TokenScope::Deploy { space: Some(name) }]
    };
    let made = app
        .auth
        .create_connect_token(
            &p,
            NewToken {
                label: form.label.trim().to_owned(),
                scopes,
                expires_at: Some(app.auth.now() + i64::from(form.expires) * DAY_MS),
                user: None,
            },
            |p, now| p.require_recent_session_sign_in(now),
        )
        .await;
    let issued = match made {
        Ok(issued) => issued,
        Err(e) if e.code == ErrorCode::AuthRecentSigninRequired => return sign_in_again(),
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let hub = &app.hub_origin;
    let body = format!(
        "<p>This is the token. It is shown only now: copy it.</p>\
         <p><code class=\"value\">{value}</code></p>\
         <h2>In R or RStudio</h2>\
         <pre>rsconnect::addServer(\"{hub}\", name = \"openseat\")\n\
         rsconnect::connectApiUser(server = \"openseat\", apiKey = \"&lt;the token&gt;\")</pre>\
         <h2>In Positron or VS Code</h2>\
         <p>In Posit Publisher, add a credential of the kind Posit Connect with the server URL \
         <code>{hub}</code> and the token as its API key.</p>\
         <h2>With rsconnect-python</h2>\
         <pre>rsconnect add --server {hub} --name openseat --api-key &lt;the token&gt;</pre>{back}",
        value = escape(&issued.value),
        hub = escape(hub),
        back = back(),
    );
    page(
        &app,
        &ctx,
        StatusCode::CREATED,
        "Token created",
        Note::None,
        &body,
    )
}

pub async fn revoke(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return sign_in_again();
    };
    // A token of the Hub's form is revoked with the CLI; this form only
    // revokes the Connect tokens it lists.
    let Ok(id) = id.parse::<TokenId>() else {
        return redirect(StatusCode::SEE_OTHER, ACCOUNT_PAGE_PATH);
    };
    let listed = app.auth.list_tokens(&p, None).await.unwrap_or_default();
    if listed
        .iter()
        .any(|t| t.id == id && t.form == TokenForm::Connect)
        && let Err(e) = app.auth.revoke_token(&p, id).await
    {
        return error_page(&app, &ctx, &e);
    }
    redirect(StatusCode::SEE_OTHER, ACCOUNT_PAGE_PATH)
}
