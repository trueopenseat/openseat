//! `/auth/device`: where a signed-in user types the code that
//! `openseat login` printed, sees what is asking, and approves or denies.
//!
//! The grant cannot prove that the person here is at the machine that
//! asked. The page therefore shows what the request says about itself,
//! marked as the requester's own claim, where it came from, what it asks
//! for and which account it would use; and only Approve grants anything.
//! Every form is a `POST`, which the origin rule of the Hub host refuses
//! from any other origin.

use super::{
    DEVICE_PATH, Note, SIGNIN_PATH, SIGNOUT_PATH, add_cookie, escape, page, redirect, status_of,
};
use crate::api::{Ctx, HostTransport, session_cookie};
use crate::state::App;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_auth::device::{AdminGrant, Approved, DeviceDecision, DeviceRequestView};
use openseat_types::api::device::display_user_code;
use openseat_types::api::encode_segment;
use openseat_types::api::tokens::TokenScope;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
pub struct DeviceForm {
    #[serde(default)]
    user_code: String,
    /// Absent when the code was typed; `approve` or `deny` from the
    /// approval page.
    #[serde(default)]
    action: String,
    #[serde(default)]
    password: String,
}

fn code_form(prefill: &str) -> String {
    format!(
        "<p>Type the code that <code>openseat login</code> shows in your terminal.</p>\
         <form method=\"post\" action=\"{DEVICE_PATH}\">\
         <label for=\"user_code\">Code</label>\
         <input id=\"user_code\" name=\"user_code\" autocomplete=\"off\" autocapitalize=\"characters\" \
         spellcheck=\"false\" required autofocus value=\"{}\">\
         <button type=\"submit\">Continue</button></form>",
        escape(prefill)
    )
}

/// What a scope lets its holder do, in a few words.
fn scope_meaning(scope: &TokenScope) -> String {
    match scope {
        TokenScope::Read => "read: see your spaces, their state and their logs".to_owned(),
        TokenScope::Deploy { space: None } => {
            "deploy: deploy to and change every space you may".to_owned()
        }
        TokenScope::Deploy { space: Some(space) } => {
            format!("deploy:{space}: deploy to and change the space {space}")
        }
        TokenScope::Run { space: None } => "run: start runs in every space you may".to_owned(),
        TokenScope::Run { space: Some(space) } => {
            format!("run:{space}: start runs in the space {space}")
        }
        TokenScope::Admin => {
            "admin: administer this Hub: its users, groups, tokens and every space".to_owned()
        }
    }
}

fn approval_body(view: &DeviceRequestView, user: &str) -> String {
    let scopes: String = view
        .scopes
        .iter()
        .map(|s| format!("<dd>{}</dd>", escape(&scope_meaning(s))))
        .collect();
    let mut body = format!(
        "<p>A program asks to sign in to this Hub as you, for 30 days.</p>\
         <dl>\
         <dt>What it says it is (supplied by the requester, not checked)</dt>\
         <dd class=\"claimed\">{}</dd>\
         <dt>The address the request came from</dt><dd>{}</dd>\
         <dt>What it asks for</dt>{scopes}\
         <dt>The account it would use</dt><dd>{}</dd>\
         <dt>Code</dt><dd>{}</dd>\
         </dl>\
         <p>Approve only if you ran <code>openseat login</code> yourself just now and this is \
         its code. If someone sent you the code or the link, choose Deny: approving would let \
         them act as you.</p>",
        escape(&view.label),
        escape(&view.client_addr.to_string()),
        escape(user),
        escape(&display_user_code(&view.user_code)),
    );
    let hidden = format!(
        "<input type=\"hidden\" name=\"user_code\" value=\"{}\">",
        escape(&view.user_code)
    );
    let approve = |extra: &str| {
        format!(
            "<form method=\"post\" action=\"{DEVICE_PATH}\">{hidden}\
             <input type=\"hidden\" name=\"action\" value=\"approve\">{extra}\
             <button type=\"submit\">Approve</button></form>"
        )
    };
    // What makes the page ask for a new sign-in: the `admin` scope, or a
    // request for a recent sign-in (`openseat login --fresh`).
    let admin = view.scopes.contains(&TokenScope::Admin);
    let needs = if admin {
        "The <code>admin</code> scope needs"
    } else if view.fresh {
        "A recent sign-in, which this request asks for, needs"
    } else {
        "Your sign-in is more than five minutes old, so approving needs"
    };
    match &view.admin {
        AdminGrant::SessionRecent => body.push_str(&approve("")),
        AdminGrant::SignInAgain => body.push_str(&format!(
            "<p class=\"note\" role=\"alert\">Your sign-in is more than five minutes old, and \
             this account has no password the Hub can check. To approve, sign out and sign in \
             again; you come back to this request with its code kept, and can approve then.</p>\
             <form method=\"post\" action=\"{SIGNOUT_PATH}?return={}\">\
             <button type=\"submit\">Sign out and sign in again</button></form>",
            encode_segment(&format!("{DEVICE_PATH}?user_code={}", view.user_code))
        )),
        AdminGrant::NotAllowed if admin => body.push_str(
            "<p class=\"note\" role=\"alert\">This request asks for the <code>admin</code> \
             scope, which your account cannot grant here. You can only deny it.</p>",
        ),
        AdminGrant::NotAllowed => body.push_str(
            "<p class=\"note\" role=\"alert\">This request asks for a recent sign-in, which \
             your account cannot prove here: its provider cannot say when you signed in, or the \
             operator has not set it to be asked. You can only deny it.</p>",
        ),
        AdminGrant::Password => body.push_str(&approve(&format!(
            "<label for=\"password\">{needs} your password again</label>\
             <input id=\"password\" name=\"password\" type=\"password\" \
             autocomplete=\"current-password\" required>",
        ))),
        AdminGrant::HostPassword(name) => body.push_str(&approve(&format!(
            "<label for=\"password\">{needs} the password of your host account <code>{}</code> \
             again</label>\
             <input id=\"password\" name=\"password\" type=\"password\" \
             autocomplete=\"current-password\" required>",
            escape(name)
        ))),
        AdminGrant::Provider(name) => {
            body.push_str(&format!(
                "<p>{needs} you to sign in again at {}. Approve takes you there; the request \
                 is granted when you come back.</p>",
                escape(name)
            ));
            body.push_str(&approve(""));
        }
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"{DEVICE_PATH}\">{hidden}\
         <input type=\"hidden\" name=\"action\" value=\"deny\">\
         <button type=\"submit\" class=\"deny\">Deny</button></form>"
    ));
    body
}

/// The page after an approval.
pub fn approved(app: &App, ctx: &Ctx, approved: &Approved) -> Response {
    let scopes: Vec<String> = approved.scopes.iter().map(ToString::to_string).collect();
    let body = format!(
        "<p>The sign-in is approved, with the scopes <code>{}</code>. Go back to the terminal: \
         <code>openseat login</code> finishes within a few seconds.</p>\
         <p>The token is listed by <code>openseat tokens list</code> and can be revoked \
         there.</p>",
        escape(&scopes.join(" "))
    );
    page(app, ctx, StatusCode::OK, "Approved", Note::None, &body)
}

async fn signed_in(app: &App, ctx: &Ctx, headers: &HeaderMap) -> Option<Principal> {
    let value = session_cookie(app, headers, ctx.https)?;
    app.auth
        .authenticate_session(value, Some(ctx.client))
        .await
        .ok()
}

fn to_sign_in() -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(DEVICE_PATH)),
    )
}

#[derive(Deserialize, Default)]
pub struct ShowQuery {
    #[serde(default)]
    user_code: String,
}

pub async fn show(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Query(query): Query<ShowQuery>,
) -> Response {
    if signed_in(&app, &ctx, &headers).await.is_none() {
        return to_sign_in();
    }
    page(
        &app,
        &ctx,
        StatusCode::OK,
        "Sign in from the command line",
        Note::None,
        &code_form(&query.user_code.chars().take(32).collect::<String>()),
    )
}

pub async fn submit(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    HostTransport(transport): HostTransport,
    headers: HeaderMap,
    Form(form): Form<DeviceForm>,
) -> Response {
    let Some(principal) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let again = |error: &openseat_types::Error| {
        page(
            &app,
            &ctx,
            status_of(error.code),
            "Sign in from the command line",
            Note::Error(&error.message),
            &code_form(""),
        )
    };
    let approve = match form.action.as_str() {
        "approve" => true,
        "deny" => false,
        // The code was typed: show what it stands for. Nothing is granted.
        _ => {
            return match app
                .auth
                .device_request(&principal, &form.user_code, ctx.client)
                .await
            {
                Ok(view) => page(
                    &app,
                    &ctx,
                    StatusCode::OK,
                    "Approve this sign-in?",
                    Note::None,
                    &approval_body(&view, &principal.user.name),
                ),
                Err(error) => again(&error),
            };
        }
    };
    let password = (!form.password.is_empty()).then_some(form.password.as_str());
    let decision = app
        .auth
        .device_decide_over(
            &principal,
            &form.user_code,
            approve,
            password,
            ctx.client,
            transport,
        )
        .await;
    match decision {
        Ok(DeviceDecision::Approved(done)) => approved(&app, &ctx, &done),
        Ok(DeviceDecision::Denied) => page(
            &app,
            &ctx,
            StatusCode::OK,
            "Denied",
            Note::None,
            "<p>The sign-in was denied. Nothing was granted.</p>",
        ),
        Ok(DeviceDecision::SignInAgain(start)) => {
            let Some(cookie) = app.auth.cookies().start(&start, ctx.https) else {
                return page(
                    &app,
                    &ctx,
                    StatusCode::BAD_REQUEST,
                    "Approve this sign-in?",
                    Note::Error(
                        "This Hub was reached over plain HTTP, where it sets no cookies. Use \
                         its https address.",
                    ),
                    "",
                );
            };
            // A link, not a redirect: a browser applies the page's form
            // policy to the redirects that follow a form.
            let body = format!(
                "<p>Nothing is granted yet. Sign in again at your provider to approve the \
                 request.</p>\
                 <a class=\"choice\" href=\"{}\">Continue to sign in again</a>",
                escape(&start.redirect)
            );
            let mut response = page(
                &app,
                &ctx,
                StatusCode::OK,
                "Sign in again",
                Note::None,
                &body,
            );
            add_cookie(&mut response, Some(cookie));
            response
        }
        Err(error) => again(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_requester_supplied_cannot_break_out_of_the_page() {
        let view = DeviceRequestView {
            user_code: "ABCD2345".to_owned(),
            label: "</dd><script>alert(1)</script><form action=\"https://evil.example\">".into(),
            client_addr: "192.0.2.7".parse().unwrap(),
            scopes: vec![TokenScope::Read, TokenScope::Admin],
            fresh: false,
            admin: AdminGrant::Password,
        };
        let body = approval_body(&view, "ada");
        assert!(!body.contains("<script>"));
        assert!(!body.contains("evil.example\">"));
        assert!(body.contains("supplied by the requester"));
        assert!(body.contains("192.0.2.7"));
        assert!(body.contains("ABCD-2345"));
        assert!(body.contains("value=\"approve\""));
        assert!(body.contains("value=\"deny\""));
        assert!(body.contains("name=\"password\""));
    }

    #[test]
    fn a_request_the_user_cannot_grant_offers_only_deny() {
        let view = DeviceRequestView {
            user_code: "ABCD2345".to_owned(),
            label: "ci".to_owned(),
            client_addr: "192.0.2.7".parse().unwrap(),
            scopes: vec![TokenScope::Admin],
            fresh: false,
            admin: AdminGrant::NotAllowed,
        };
        let body = approval_body(&view, "bob");
        assert!(!body.contains("value=\"approve\""));
        assert!(body.contains("value=\"deny\""));
    }

    #[test]
    fn a_request_for_a_recent_sign_in_asks_for_the_password_and_says_why() {
        let view = DeviceRequestView {
            user_code: "ABCD2345".to_owned(),
            label: "laptop".to_owned(),
            client_addr: "192.0.2.7".parse().unwrap(),
            scopes: vec![TokenScope::Read],
            fresh: true,
            admin: AdminGrant::Password,
        };
        let body = approval_body(&view, "ada");
        assert!(body.contains("A recent sign-in, which this request asks for, needs"));
        assert!(body.contains("name=\"password\""));
        assert!(!body.contains("<code>admin</code>"));
        let view = DeviceRequestView {
            admin: AdminGrant::Provider("Corp".to_owned()),
            ..view
        };
        let body = approval_body(&view, "ada");
        assert!(body.contains("you to sign in again at Corp"));
        assert!(body.contains("value=\"approve\""));
    }
}
