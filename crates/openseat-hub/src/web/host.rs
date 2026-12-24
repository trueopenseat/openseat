//! Sign-in with a host account (stage 3c, §2): the form on the sign-in
//! page, posted to `/auth/signin/<id>` of the provider of type `pam`.
//!
//! The password goes to `openseat-pam` and nowhere else: it is not
//! logged, not shown again, and wiped from the form when the request is
//! done.

use super::signin::{landing_of, safe_return, signin_page};
use super::{Note, SIGNIN_PATH, add_cookie, escape, redirect, status_of};
use crate::api::{Ctx, HostTransport, cookie_value};
use crate::state::App;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::provider::ProviderStatus;
use openseat_auth::session::CookieKind;
use openseat_types::Fault;
use openseat_types::api::encode_segment;
use openseat_types::config::ProviderKind;
use serde::Deserialize;
use std::sync::Arc;
use zeroize::Zeroize;

#[derive(Deserialize)]
pub struct HostForm {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default, rename = "return")]
    return_to: String,
}

impl Drop for HostForm {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

/// Whether the provider is one of host accounts.
pub(super) fn is_host(provider: &ProviderStatus) -> bool {
    provider.kind == ProviderKind::Pam
}

/// The form of each usable provider of host accounts, for the sign-in
/// page. Empty when there is none.
pub(super) fn forms(app: &App, username: &str, return_to: &str) -> String {
    app.auth
        .providers()
        .iter()
        .filter(|p| is_host(p) && p.problem.is_none())
        .map(|p| form(p, username, return_to))
        .collect()
}

fn form(provider: &ProviderStatus, username: &str, return_to: &str) -> String {
    let id = encode_segment(&provider.id);
    format!(
        "<p class=\"or\">Or sign in with your account on this server ({}):</p>\
         <form method=\"post\" action=\"{SIGNIN_PATH}/{id}\">\
         <input type=\"hidden\" name=\"return\" value=\"{}\">\
         <label for=\"host-username-{id}\">Host user name</label>\
         <input id=\"host-username-{id}\" name=\"username\" autocomplete=\"username\" required \
         value=\"{}\">\
         <label for=\"host-password-{id}\">Host password</label>\
         <input id=\"host-password-{id}\" name=\"password\" type=\"password\" \
         autocomplete=\"current-password\" required>\
         <button type=\"submit\">Sign in with {}</button></form>",
        escape(&provider.name),
        escape(return_to),
        escape(username),
        escape(&provider.name)
    )
}

pub async fn submit(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    HostTransport(transport): HostTransport,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<HostForm>,
) -> Response {
    let return_to = safe_return(&form.return_to);
    let known = cookie_value(&app, &headers, CookieKind::Known, ctx.https);
    let signed_in = app
        .auth
        .sign_in_with_host_password(
            &id,
            &form.username,
            &form.password,
            ctx.client,
            transport,
            known,
        )
        .await;
    let error = match signed_in {
        Ok(done) => {
            let Some(cookie) = app
                .auth
                .cookies()
                .set(CookieKind::Session, &done.sign_in.value, ctx.https)
                .and_then(|c| HeaderValue::from_str(&c).ok())
            else {
                let _ = app.auth.sign_out(done.sign_in.session.id).await;
                return signin_page(
                    &app,
                    &ctx,
                    StatusCode::BAD_REQUEST,
                    Note::Error(
                        "This Hub was reached over plain HTTP, where it sets no cookies. Use \
                         its https address.",
                    ),
                    &form.username,
                    &return_to,
                );
            };
            let to = landing_of(&app, done.sign_in.user.id, &return_to).await;
            let mut response = redirect(StatusCode::SEE_OTHER, &to);
            response.headers_mut().insert(header::SET_COOKIE, cookie);
            add_cookie(
                &mut response,
                app.auth
                    .cookies()
                    .set(CookieKind::Known, &done.known_cookie, ctx.https),
            );
            return response;
        }
        Err(error) => error,
    };
    let code = error.code.as_str();
    if error.code.fault() == Fault::Operator {
        // The message names no password. The reason the program could
        // not be used is in the log line the auth crate wrote.
        tracing::warn!(code, client = %ctx.client, "a sign-in with a host account failed: {}", error.message);
    }
    // The name typed is shown again only if it could be a host name, so
    // that a password typed into the wrong field is not.
    let username = if openseat_types::pam_protocol::valid_user_name(&form.username) {
        form.username.as_str()
    } else {
        ""
    };
    let mut response = signin_page(
        &app,
        &ctx,
        status_of(error.code),
        Note::Error(&error.message),
        username,
        &return_to,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_visitor_typed_cannot_break_out_of_the_host_form() {
        let provider = ProviderStatus {
            id: "host".to_owned(),
            name: "This <b>server</b>".to_owned(),
            kind: ProviderKind::Pam,
            problem: None,
        };
        let html = form(&provider, "\"><script>", "/x\"><b>");
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<b>"));
        assert!(html.contains("action=\"/auth/signin/host\""));
        assert!(html.contains("type=\"password\""));
    }
}
