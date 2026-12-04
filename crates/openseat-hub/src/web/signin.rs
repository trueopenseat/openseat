//! The sign-in page, the form that replaces a one-time password, and
//! signing out.
//!
//! The forms need no hidden token: the origin rule of the Hub host
//! refuses every `POST` whose `Origin` is not the Hub's own, and the
//! session cookie is `SameSite=Lax`.

use super::{CHANGE_PATH, Note, SIGNIN_PATH, SIGNOUT_PATH, add_cookie, escape, redirect};
use crate::api::{Ctx, cookie_value, session_cookie};
use crate::state::App;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::pam::KnownCookie;
use openseat_auth::session::CookieKind;
use openseat_types::ErrorCode;
use openseat_types::api::auth::{MIN_PASSWORD_LEN, PasswordChangeRequired};
use openseat_types::api::encode_segment;
use openseat_types::ports::ReturnPath;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    /// Where to go after signing in: a path on the Hub host.
    #[serde(default, rename = "return")]
    return_to: Option<String>,
}

#[derive(Deserialize)]
pub struct SignInForm {
    username: String,
    password: String,
    #[serde(default, rename = "return")]
    return_to: String,
}

#[derive(Deserialize)]
pub struct ChangeForm {
    change_token: String,
    username: String,
    new_password: String,
    new_password_again: String,
    #[serde(default, rename = "return")]
    return_to: String,
}

/// The path to go to after signing in. Only a path on this host: anything
/// that could be read as another host goes to the front page.
pub(super) fn safe_return(path: &str) -> String {
    ReturnPath::or_root(path).as_str().to_owned()
}

fn signin_form(username: &str, return_to: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{SIGNIN_PATH}\">\
         <input type=\"hidden\" name=\"return\" value=\"{}\">\
         <label for=\"username\">User name</label>\
         <input id=\"username\" name=\"username\" autocomplete=\"username\" required autofocus \
         value=\"{}\">\
         <label for=\"password\">Password</label>\
         <input id=\"password\" name=\"password\" type=\"password\" \
         autocomplete=\"current-password\" required>\
         <button type=\"submit\">Sign in</button></form>",
        escape(return_to),
        escape(username)
    )
}

fn change_form(username: &str, change_token: &str, return_to: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{CHANGE_PATH}\">\
         <input type=\"hidden\" name=\"return\" value=\"{}\">\
         <input type=\"hidden\" name=\"username\" value=\"{}\">\
         <input type=\"hidden\" name=\"change_token\" value=\"{}\">\
         <label for=\"new_password\">New password (at least {MIN_PASSWORD_LEN} characters)</label>\
         <input id=\"new_password\" name=\"new_password\" type=\"password\" \
         autocomplete=\"new-password\" required minlength=\"{MIN_PASSWORD_LEN}\" autofocus>\
         <label for=\"new_password_again\">New password again</label>\
         <input id=\"new_password_again\" name=\"new_password_again\" type=\"password\" \
         autocomplete=\"new-password\" required>\
         <button type=\"submit\">Set password</button></form>",
        escape(return_to),
        escape(username),
        escape(change_token)
    )
}

use super::status_of;

/// The sign-in page's form, and under it the providers that can be used.
pub(super) fn signin_body(app: &App, username: &str, return_to: &str) -> String {
    let mut body = signin_form(username, return_to);
    // Host accounts sign in with a form of their own (stage 3c).
    body.push_str(&super::host::forms(app, username, return_to));
    let providers: Vec<_> = app
        .auth
        .providers()
        .into_iter()
        .filter(|p| p.problem.is_none() && !super::host::is_host(p))
        .collect();
    if providers.is_empty() {
        return body;
    }
    body.push_str("<p class=\"or\">Or sign in with your organisation's account:</p>");
    for provider in providers {
        body.push_str(&format!(
            "<a class=\"choice\" href=\"{SIGNIN_PATH}/{}?return={}\">Sign in with {}</a>",
            encode_segment(&provider.id),
            encode_segment(return_to),
            escape(&provider.name)
        ));
    }
    body
}

/// The front page: who is signed in, or the way to the sign-in page.
pub async fn home(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let signed_in = match session_cookie(&app, &headers, ctx.https) {
        Some(value) => app
            .auth
            .authenticate_session(value, Some(ctx.client))
            .await
            .ok(),
        None => None,
    };
    let Some(principal) = signed_in else {
        return redirect(StatusCode::SEE_OTHER, SIGNIN_PATH);
    };
    let body = format!(
        "<p>You are signed in as <strong>{}</strong>. Spaces are deployed and managed with the \
         <code>openseat</code> command.</p>\
         <form method=\"post\" action=\"{SIGNOUT_PATH}\"><button type=\"submit\">Sign out</button>\
         </form>",
        escape(&principal.user.name)
    );
    super::page(
        &app,
        &ctx,
        StatusCode::OK,
        "Open Seat Hub",
        Note::None,
        &body,
    )
}

pub async fn show(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    Query(query): Query<PageQuery>,
) -> Response {
    let return_to = safe_return(query.return_to.as_deref().unwrap_or("/"));
    super::page(
        &app,
        &ctx,
        StatusCode::OK,
        "Sign in",
        Note::None,
        &signin_body(&app, "", &return_to),
    )
}

pub async fn submit(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    Form(form): Form<SignInForm>,
) -> Response {
    let return_to = safe_return(&form.return_to);
    let signed_in = app
        .auth
        .sign_in(&form.username, &form.password, ctx.client)
        .await;
    if let Some(metrics) = &app.metrics {
        let result = signed_in.as_ref().map(|_| ()).map_err(|e| e.code);
        metrics.sign_in_attempt("local", super::saml::outcome(result));
    }
    let error = match signed_in {
        Ok(signed_in) => {
            let Some(cookie) = app
                .auth
                .cookies()
                .set(CookieKind::Session, &signed_in.value, ctx.https)
                .and_then(|c| HeaderValue::from_str(&c).ok())
            else {
                // No cookie may be set on this request; the session is
                // of no use to anyone.
                let _ = app.auth.sign_out(signed_in.session.id).await;
                return super::page(
                    &app,
                    &ctx,
                    StatusCode::BAD_REQUEST,
                    "Sign in",
                    Note::Error(
                        "This Hub was reached over plain HTTP, where it sets no cookies. Use \
                         its https address.",
                    ),
                    &signin_body(&app, &form.username, &return_to),
                );
            };
            let mut response = redirect(StatusCode::SEE_OTHER, &return_to);
            response.headers_mut().insert(header::SET_COOKIE, cookie);
            return response;
        }
        Err(error) => error,
    };
    if error.code == ErrorCode::AuthPasswordChangeRequired {
        let token = error
            .detail
            .clone()
            .and_then(|d| serde_json::from_value::<PasswordChangeRequired>(d).ok());
        if let Some(token) = token {
            return super::page(
                &app,
                &ctx,
                StatusCode::OK,
                "Choose a new password",
                Note::Info("This account has a one-time password. Choose your own to go on."),
                &change_form(&form.username, &token.change_token, &return_to),
            );
        }
    }
    super::page(
        &app,
        &ctx,
        status_of(error.code),
        "Sign in",
        Note::Error(&error.message),
        &signin_body(&app, &form.username, &return_to),
    )
}

pub async fn change(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    Form(form): Form<ChangeForm>,
) -> Response {
    let return_to = safe_return(&form.return_to);
    let again = |note: &str, status: StatusCode| {
        super::page(
            &app,
            &ctx,
            status,
            "Choose a new password",
            Note::Error(note),
            &change_form(&form.username, &form.change_token, &return_to),
        )
    };
    if form.new_password != form.new_password_again {
        return again(
            "The two passwords are not the same. Type the new password twice.",
            StatusCode::BAD_REQUEST,
        );
    }
    let changed = app
        .auth
        .change_password_with_token(&form.change_token, &form.new_password, Some(ctx.client))
        .await;
    match changed {
        Ok(_) => super::page(
            &app,
            &ctx,
            StatusCode::OK,
            "Sign in",
            Note::Info(
                "The password is changed. Sign in with it. Tokens made before the change are \
                 revoked: run `openseat login` again where one was used.",
            ),
            &signin_body(&app, &form.username, &return_to),
        ),
        // The policy refused the password: the token is still good.
        Err(error) if error.code == ErrorCode::RequestInvalid => {
            again(&error.message, StatusCode::BAD_REQUEST)
        }
        Err(error) => super::page(
            &app,
            &ctx,
            status_of(error.code),
            "Sign in",
            Note::Error(&error.message),
            &signin_body(&app, &form.username, &return_to),
        ),
    }
}

pub async fn sign_out(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let mut known = None;
    if let Some(value) = session_cookie(&app, &headers, ctx.https)
        && let Ok(principal) = app.auth.authenticate_session(value, Some(ctx.client)).await
        && let Some(session) = principal.session
    {
        let _ = app.auth.sign_out(session).await;
        // This browser no longer counts as known to the account.
        if let Some(value) = cookie_value(&app, &headers, CookieKind::Known, ctx.https) {
            known = app
                .auth
                .known_after_sign_out(principal.user.id, value)
                .await
                .ok();
        }
    }
    let mut response = redirect(StatusCode::SEE_OTHER, SIGNIN_PATH);
    if let Some(cookie) = app
        .auth
        .cookies()
        .clear(CookieKind::Session, ctx.https)
        .and_then(|c| HeaderValue::from_str(&c).ok())
    {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    let cookies = app.auth.cookies();
    match known {
        Some(KnownCookie::Clear) => {
            add_cookie(&mut response, cookies.clear(CookieKind::Known, ctx.https));
        }
        Some(KnownCookie::Set(value)) => {
            add_cookie(
                &mut response,
                cookies.set(CookieKind::Known, &value, ctx.https),
            );
        }
        Some(KnownCookie::Keep) | None => {}
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_return_address_never_leaves_the_hub_host() {
        assert_eq!(
            safe_return("/auth/authorize?space=x&state=y"),
            "/auth/authorize?space=x&state=y"
        );
        for hostile in [
            "https://evil.example.com/",
            "//evil.example.com/",
            "/\\evil.example.com",
            "evil",
            "",
            "/a\r\nSet-Cookie: x=y",
        ] {
            assert_eq!(safe_return(hostile), "/", "{hostile:?}");
        }
    }

    #[test]
    fn what_a_visitor_typed_cannot_break_out_of_the_form() {
        let form = signin_form("\"><script>alert(1)</script>", "/x\"><b>");
        assert!(!form.contains("<script>"));
        assert!(!form.contains("<b>"));
        let form = change_form("a", "osc_\"x", "/");
        assert!(form.contains("osc_&quot;x"));
    }
}
