//! The account page's tokens for Posit Connect's clients (stage 3b §7):
//! the list, a form that creates one, and a revoke button per token.
//!
//! Creating a token here asks for the same fresh proof as the tokens page
//! (DB-17, DB-23): the password typed again, or a sign-in again at a
//! provider the operator set `fresh_sign_in` on, at most five minutes
//! old. The forms are protected as the page's others are: the Hub host
//! refuses a `POST` with a cookie whose `Origin` is not its own.

use super::account::signed_in;
use super::{Note, SIGNIN_PATH, escape, page, redirect, status_of};
use crate::api::{Ctx, HostTransport};
use crate::state::App;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_auth::token::NewToken;
use openseat_store::model::Token;
use openseat_types::api::encode_segment;
use openseat_types::api::integrations::ACCOUNT_PAGE_PATH;
use openseat_types::api::tokens::{TokenForm, TokenScope};
use openseat_types::id::{SpaceName, TokenId};
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::sync::Arc;
use zeroize::Zeroize;

/// The form that creates a token.
pub const NEW_ROUTE: &str = "/auth/account/connect-tokens/new";
/// Where the form is sent.
pub const CREATE_ROUTE: &str = "/auth/account/connect-tokens";
/// Revoking one token.
pub const REVOKE_ROUTE: &str = "/auth/account/connect-tokens/{id}/revoke";

pub(super) const DAY_MS: i64 = 24 * 3600 * 1000;

/// The expiries the form offers, in days, where the operator's
/// `auth.token_max_lifetime` allows them.
const EXPIRIES: [u32; 3] = [30, 90, 365];
/// The expiry chosen unless the person chooses another, in days.
const DEFAULT_EXPIRY: u32 = 90;
/// The longest label, in bytes, as the Hub's API takes it.
pub(super) const MAX_LABEL_BYTES: usize = 200;

/// The expiries the form offers, in days: those of [`EXPIRIES`] within the
/// maximum, and the maximum itself (in whole days, at least one) when it
/// is none of them.
pub(super) fn expiries(app: &App) -> Vec<u32> {
    expiries_within(u128::from(app.config.auth.token_max_lifetime.as_millis()))
}

fn expiries_within(max_ms: u128) -> Vec<u32> {
    let max = u32::try_from(max_ms / DAY_MS as u128)
        .unwrap_or(u32::MAX)
        .max(1);
    let mut offered: Vec<u32> = EXPIRIES.into_iter().filter(|d| *d <= max).collect();
    if !offered.contains(&max) {
        offered.push(max);
    }
    offered
}

/// The expiry chosen first: [`DEFAULT_EXPIRY`], or the longest offered if
/// that is shorter.
fn default_expiry(offered: &[u32]) -> u32 {
    offered
        .iter()
        .copied()
        .filter(|d| *d <= DEFAULT_EXPIRY)
        .max()
        .unwrap_or(DEFAULT_EXPIRY)
}

pub(super) fn shown_time(at: i64) -> String {
    escape(&openseat_types::api::Timestamp::from_millis(at).to_string())
}

/// The section of the account page; empty while the extension is off.
/// Tokens that have expired are not listed.
pub async fn section(app: &App, p: &Principal) -> String {
    if !app.config.extensions.connect.enabled {
        return String::new();
    }
    let mut out = String::from(
        "<section><h2>Tokens for Posit Connect's clients</h2>\
         <p>RStudio, Positron and <code>rsconnect-python</code> publish to this Hub with one of \
         these tokens as their API key. A token can only publish through them.</p>",
    );
    let listed = app.auth.list_tokens(p, None).await;
    out.push_str(&listed_tokens(listed.as_deref(), app.auth.now()));
    out.push_str(&format!(
        "<p><a class=\"choice\" href=\"{NEW_ROUTE}\">Create a token</a></p></section>"
    ));
    out
}

/// The list of the section: the Connect tokens that have not expired, each
/// with its last use and a revoke button. A list that could not be read
/// says so, and not that there are none.
fn listed_tokens(listed: Result<&[Token], &Error>, now: i64) -> String {
    let Ok(tokens) = listed else {
        return "<p class=\"state\">Your tokens could not be read just now. Reload the page to \
                try again.</p>"
            .to_owned();
    };
    let mut out = String::new();
    for token in tokens
        .iter()
        .filter(|t| t.form == TokenForm::Connect && t.expires_at > now)
    {
        let used = token
            .last_used_at
            .map_or_else(|| "Never".to_owned(), shown_time);
        out.push_str(&format!(
            "<dl><dt>Label</dt><dd>{}</dd><dt>Scopes</dt><dd>{}</dd>\
             <dt>Expires</dt><dd>{}</dd><dt>Last used</dt><dd>{used}</dd></dl>\
             <form method=\"post\" action=\"/auth/account/connect-tokens/{}/revoke\">\
             <button type=\"submit\" class=\"deny\">Revoke</button></form>",
            escape(&token.label),
            escape(&token.scopes.join(" ")),
            shown_time(token.expires_at),
            token.id,
        ));
    }
    if out.is_empty() {
        out.push_str("<p class=\"state\">You have none.</p>");
    }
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

fn form_body(app: &App, proof: &str) -> String {
    let offered = expiries(app);
    let chosen = default_expiry(&offered);
    let options: String = offered
        .iter()
        .map(|d| {
            let selected = if *d == chosen { " selected" } else { "" };
            let unit = if *d == 1 { "day" } else { "days" };
            format!("<option value=\"{d}\"{selected}>{d} {unit}</option>")
        })
        .collect();
    format!(
        "<form method=\"post\" action=\"{CREATE_ROUTE}\">\
         <label for=\"label\">Label (at most {MAX_LABEL_BYTES} bytes: as many letters of plain \
         ASCII, fewer of others)</label>\
         <input id=\"label\" name=\"label\" required maxlength=\"{MAX_LABEL_BYTES}\" autofocus>\
         <label for=\"expires\">Expires after</label>\
         <select id=\"expires\" name=\"expires\">{options}</select>\
         <label for=\"space\">Only for the space (optional)</label>\
         <input id=\"space\" name=\"space\">{proof}\
         <button type=\"submit\">Create</button></form>"
    )
}

/// The form page, with its proof part by how the account proves who it is.
async fn form_page(
    app: &App,
    ctx: &Ctx,
    p: &Principal,
    status: StatusCode,
    note: Note<'_>,
) -> Response {
    let body = format!(
        "{}{}",
        super::tokens::proof_section(app, p, "connect", |proof| form_body(app, proof)).await,
        back()
    );
    page(
        app,
        ctx,
        status,
        "A token for Posit Connect's clients",
        note,
        &body,
    )
}

/// The form.
pub async fn new(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return sign_in_again();
    };
    if !app.config.extensions.connect.enabled {
        return disabled(&app, &ctx);
    }
    form_page(&app, &ctx, &p, StatusCode::OK, Note::None).await
}

#[derive(Deserialize)]
pub struct CreateForm {
    label: String,
    expires: u32,
    #[serde(default)]
    space: String,
    #[serde(default)]
    password: String,
}

impl Drop for CreateForm {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

pub async fn create(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    HostTransport(transport): HostTransport,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return sign_in_again();
    };
    if !app.config.extensions.connect.enabled {
        return disabled(&app, &ctx);
    }
    if !expiries(&app).contains(&form.expires) {
        let error = Error::new(
            ErrorCode::RequestInvalid,
            "Choose one of the expiries offered.",
        );
        return error_page(&app, &ctx, &error);
    }
    if form.label.trim().len() > MAX_LABEL_BYTES {
        let error = Error::new(
            ErrorCode::RequestInvalid,
            format!(
                "The label is too long: at most {MAX_LABEL_BYTES} bytes, as many letters of plain \
                 ASCII and fewer of others."
            ),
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
    let password = (!form.password.is_empty()).then_some(form.password.as_str());
    let proof = match app
        .auth
        .prove_fresh(&p, password, ctx.client, transport)
        .await
    {
        Ok(proof) => proof,
        Err(e) => {
            return form_page(&app, &ctx, &p, status_of(e.code), Note::Error(&e.message)).await;
        }
    };
    let made = app
        .auth
        .create_connect_token_proved(
            &p,
            NewToken {
                label: form.label.trim().to_owned(),
                scopes: scopes.into_iter().map(Into::into).collect(),
                expires_at: Some(app.auth.now() + i64::from(form.expires) * DAY_MS),
                user: None,
            },
            proof,
        )
        .await;
    let issued = match made {
        Ok(issued) => issued,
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

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::id::UserId;

    const DAY: u128 = DAY_MS as u128;

    #[test]
    fn the_expiries_offered_stay_within_the_maximum() {
        assert_eq!(expiries_within(365 * DAY), [30, 90, 365]);
        assert_eq!(default_expiry(&expiries_within(365 * DAY)), 90);
        assert_eq!(expiries_within(60 * DAY), [30, 60]);
        assert_eq!(default_expiry(&expiries_within(60 * DAY)), 60);
        assert_eq!(expiries_within(90 * DAY), [30, 90]);
        assert_eq!(expiries_within(10 * DAY + 5), [10]);
        assert_eq!(default_expiry(&expiries_within(10 * DAY)), 10);
        // A maximum that is not a whole number of days: whole days only,
        // at least one.
        assert_eq!(expiries_within(DAY + DAY / 2), [1]);
        assert_eq!(expiries_within(730 * DAY), [30, 90, 365, 730]);
        assert_eq!(default_expiry(&expiries_within(730 * DAY)), 90);
    }

    fn token(label: &str, form: TokenForm, expires_at: i64, used: Option<i64>) -> Token {
        Token {
            id: openseat_types::id::TokenId::new(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            user_id: UserId::new(),
            hash: String::new(),
            scopes: vec!["deploy".to_owned()],
            expires_at,
            last_used_at: used,
            label: label.to_owned(),
            interactive: false,
            signed_in_at: None,
            form,
        }
    }

    #[test]
    fn the_list_shows_live_connect_tokens_with_their_last_use_and_says_when_it_failed() {
        let now = 1_800_000_000_000;
        let tokens = [
            token("laptop", TokenForm::Connect, now + DAY_MS, Some(now - 1000)),
            token("unused", TokenForm::Connect, now + DAY_MS, None),
            token("gone", TokenForm::Connect, now, None),
            token("cli", TokenForm::Hub, now + DAY_MS, None),
        ];
        let html = listed_tokens(Ok(&tokens), now);
        assert!(html.contains("laptop") && html.contains("unused"), "{html}");
        assert!(!html.contains("gone") && !html.contains("cli"), "{html}");
        assert!(html.contains("<dt>Last used</dt><dd>Never</dd>"), "{html}");
        let used = openseat_types::api::Timestamp::from_millis(now - 1000).to_string();
        assert!(html.contains(&used), "{html}");
        assert!(!html.contains("You have none"));

        let html = listed_tokens(Ok(&tokens[2..]), now);
        assert!(html.contains("You have none"), "{html}");

        let error = Error::new(ErrorCode::StorageDatabaseUnavailable, "down");
        let html = listed_tokens(Err(&error), now);
        assert!(!html.contains("You have none"), "{html}");
        assert!(html.contains("could not be read"), "{html}");
    }
}
