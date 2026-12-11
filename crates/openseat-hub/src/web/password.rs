//! The page that changes the password, and "sign out everywhere else"
//! (D2a, DB-17).
//!
//! The password is changed with the current one typed on the page: that
//! is the fresh proof. The session the change is made in stays; every
//! other session of the user ends and every API token is revoked, as the
//! API's change of the password does. The forms are protected as the other
//! account forms are: the Hub host refuses a `POST` with a cookie whose
//! `Origin` is not its own.

use super::account::signed_in;
use super::{Note, SIGNIN_PATH, page_with_targets, redirect, status_of};
use crate::api::Ctx;
use crate::state::App;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_types::ErrorCode;
use openseat_types::api::auth::MIN_PASSWORD_LEN;
use openseat_types::api::encode_segment;
use openseat_types::api::integrations::ACCOUNT_PAGE_PATH;
use serde::Deserialize;
use std::sync::Arc;
use zeroize::Zeroize;

/// The page, and where its form is sent.
pub const PASSWORD_ROUTE: &str = "/auth/account/password";
/// Ends every other session of the user.
pub const SIGN_OUT_OTHERS_ROUTE: &str = "/auth/account/sign-out-others";

#[derive(Deserialize)]
pub struct PasswordForm {
    current_password: String,
    new_password: String,
    new_password_again: String,
}

impl Drop for PasswordForm {
    fn drop(&mut self) {
        self.current_password.zeroize();
        self.new_password.zeroize();
        self.new_password_again.zeroize();
    }
}

fn to_sign_in() -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(PASSWORD_ROUTE)),
    )
}

fn back() -> String {
    format!("<p><a class=\"choice\" href=\"{ACCOUNT_PAGE_PATH}\">Back to your account</a></p>")
}

fn plain(app: &App, ctx: &Ctx, status: StatusCode, note: Note<'_>, body: &str) -> Response {
    page_with_targets(app, ctx, status, "Password", note, body, &[])
}

fn form_body() -> String {
    format!(
        "<form method=\"post\" action=\"{PASSWORD_ROUTE}\">\
         <label for=\"current_password\">Your password now</label>\
         <input id=\"current_password\" name=\"current_password\" type=\"password\" \
         autocomplete=\"current-password\" required autofocus>\
         <label for=\"new_password\">New password (at least {MIN_PASSWORD_LEN} characters)</label>\
         <input id=\"new_password\" name=\"new_password\" type=\"password\" \
         autocomplete=\"new-password\" required minlength=\"{MIN_PASSWORD_LEN}\">\
         <label for=\"new_password_again\">New password again</label>\
         <input id=\"new_password_again\" name=\"new_password_again\" type=\"password\" \
         autocomplete=\"new-password\" required>\
         <button type=\"submit\">Change password</button></form>\
         <p>Changing the password keeps you signed in here. It signs you out of every \
         other browser and <strong>revokes every API token of yours</strong>, the one the \
         command line uses too: run <code>openseat login</code> again where you used one.</p>"
    )
}

fn others_body() -> String {
    format!(
        "<section><h2>Sign out everywhere else</h2>\
         <p>Ends every other browser sign-in of yours and keeps this one. Your API tokens are \
         not changed; see <a href=\"{}\">your tokens</a>.</p>\
         <form method=\"post\" action=\"{SIGN_OUT_OTHERS_ROUTE}\">\
         <button type=\"submit\" class=\"deny\">Sign out everywhere else</button></form>\
         </section>",
        super::tokens::TOKENS_ROUTE
    )
}

/// What the page says to an account that has no password on this Hub.
const NO_PASSWORD: &str = "<p>This account has no password on this Hub that it may sign in \
    with: it signs in with a provider or with its account on the host, or the operator \
    allows local passwords for administrators only. Change that password where it is kept.</p>";

pub async fn show(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let mut body = if app.auth.local_password_usable(&p.user) {
        form_body()
    } else {
        NO_PASSWORD.to_owned()
    };
    body.push_str(&others_body());
    body.push_str(&back());
    plain(&app, &ctx, StatusCode::OK, Note::None, &body)
}

pub async fn change(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let again = |status: StatusCode, note: &str| {
        let body = format!("{}{}{}", form_body(), others_body(), back());
        plain(&app, &ctx, status, Note::Error(note), &body)
    };
    if !app.auth.local_password_usable(&p.user) {
        let body = format!("{NO_PASSWORD}{}", back());
        return plain(&app, &ctx, StatusCode::BAD_REQUEST, Note::None, &body);
    }
    if form.new_password != form.new_password_again {
        return again(
            StatusCode::BAD_REQUEST,
            "The two new passwords are not the same. Type the new password twice.",
        );
    }
    let changed = app
        .auth
        .change_password(
            p.user.id,
            &form.current_password,
            &form.new_password,
            p.session,
            ctx.client,
        )
        .await;
    match changed {
        Ok(_) => {
            let body = format!(
                "<p>The password is changed.</p>\
                 <ul><li>You stay signed in in this browser.</li>\
                 <li>Every other browser sign-in of yours has ended.</li>\
                 <li>Every API token of yours is revoked. Run <code>openseat login</code> again \
                 where you used one.</li></ul>{}",
                back()
            );
            plain(&app, &ctx, StatusCode::OK, Note::None, &body)
        }
        Err(e) if matches!(e.code, ErrorCode::RequestInvalid) => {
            again(StatusCode::BAD_REQUEST, &e.message)
        }
        Err(e) => again(status_of(e.code), &e.message),
    }
}

pub async fn sign_out_others(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    match app.auth.sign_out_other_sessions(&p).await {
        Ok(()) => {
            let body = format!(
                "<p>Every other browser sign-in of yours has ended, and so have the approvals of \
                 <code>openseat login</code> that were made in a browser and not yet collected. This one \
                 stays. Your API tokens are not changed.</p>{}",
                back()
            );
            plain(&app, &ctx, StatusCode::OK, Note::None, &body)
        }
        Err(e) => plain(
            &app,
            &ctx,
            status_of(e.code),
            Note::Error(&e.message),
            &back(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_asks_for_the_current_password_and_says_what_a_change_ends() {
        let body = form_body();
        assert!(body.contains("name=\"current_password\""));
        assert!(body.contains("revokes every API token"));
        assert!(!body.contains("<script"));
    }
}
