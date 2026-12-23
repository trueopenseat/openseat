//! The page of the user's own API tokens (D2a, DB-17, DB-18): the list
//! with the last use of each, a form that makes one (label, scopes,
//! expiry), and a revoke button per token.
//!
//! Making a token needs a fresh proof on this page: the password typed
//! again, or a sign-in again at the provider that is at most five minutes
//! old. An account that cannot give one is told so, with the command line's
//! command, and is never sent round in a circle: no `GET` starts a sign-in
//! at a provider. The value of a new token is shown once.

use super::account::signed_in;
use super::connect_tokens::{DAY_MS, MAX_LABEL_BYTES, expiries, shown_time};
use super::{Note, SIGNIN_PATH, add_cookie, escape, page_with_targets, redirect, status_of};
use crate::api::{Ctx, HostTransport};
use crate::state::App;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_auth::proof::FreshWay;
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

/// The page, and where its form is sent.
pub const TOKENS_ROUTE: &str = "/auth/account/tokens";
/// Revoking one token.
pub const REVOKE_ROUTE: &str = "/auth/account/tokens/{id}/revoke";
/// Sends the person to sign in again at their provider.
pub const SIGN_IN_AGAIN_ROUTE: &str = "/auth/account/tokens/sign-in-again";

/// The command line's way, for an account that cannot prove a fresh
/// sign-in on a page.
const CLI_WAY: &str = "<p>On the command line, run <code>openseat login</code>, then \
    <code>openseat tokens create --label &lt;label&gt; --scope &lt;scope&gt;</code>.</p>";

fn to_sign_in() -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(TOKENS_ROUTE)),
    )
}

fn back() -> String {
    format!("<p><a class=\"choice\" href=\"{ACCOUNT_PAGE_PATH}\">Back to your account</a></p>")
}

fn plain(app: &App, ctx: &Ctx, status: StatusCode, note: Note<'_>, body: &str) -> Response {
    page_with_targets(app, ctx, status, "Your tokens", note, body, &[])
}

/// The tokens of the user that have not expired, each with its scopes,
/// expiry and last use, and a revoke button. A list that could not be read
/// says so, and not that there are none.
fn listed(listed: Result<&[Token], &Error>, now: i64) -> String {
    let Ok(tokens) = listed else {
        return "<p class=\"state\">Your tokens could not be read just now. Reload the page to \
                try again.</p>"
            .to_owned();
    };
    let mut out = String::new();
    for token in tokens.iter().filter(|t| t.expires_at > now) {
        let used = token
            .last_used_at
            .map_or_else(|| "Never".to_owned(), shown_time);
        let kind = match token.form {
            TokenForm::Hub => "The Hub's own",
            TokenForm::Connect => "For Posit Connect's clients",
            // Not listed: the dashboard's token lives ten minutes and the
            // list leaves it out (`Auth::list_tokens`).
            TokenForm::Dashboard => "The dashboard's",
        };
        out.push_str(&format!(
            "<dl><dt>Label</dt><dd>{}</dd><dt>Kind</dt><dd>{kind}</dd>\
             <dt>Scopes</dt><dd>{}</dd><dt>Expires</dt><dd>{}</dd>\
             <dt>Last used</dt><dd>{used}</dd></dl>\
             <form method=\"post\" action=\"/auth/account/tokens/{}/revoke\">\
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

/// The form that makes a token. `proof` is the field that proves who the
/// person is again, or nothing when a sign-in at the provider just did.
fn create_form(app: &App, admin: bool, proof: &str) -> String {
    let offered = expiries(app);
    let options: String = offered
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let selected = if i == 0 { " selected" } else { "" };
            let unit = if *d == 1 { "day" } else { "days" };
            format!("<option value=\"{d}\"{selected}>{d} {unit}</option>")
        })
        .collect();
    let admin = if admin {
        "<label><input type=\"checkbox\" name=\"admin\" value=\"on\"> \
         <code>admin</code>: administer the server</label>"
    } else {
        ""
    };
    format!(
        "<form method=\"post\" action=\"{TOKENS_ROUTE}\">\
         <label for=\"label\">Label (at most {MAX_LABEL_BYTES} bytes: as many letters of plain \
         ASCII, fewer of others)</label>\
         <input id=\"label\" name=\"label\" required maxlength=\"{MAX_LABEL_BYTES}\">\
         <fieldset><legend>Scopes</legend>\
         <label><input type=\"checkbox\" name=\"read\" value=\"on\" checked> \
         <code>read</code>: read what you may read</label>\
         <label><input type=\"checkbox\" name=\"deploy\" value=\"on\"> \
         <code>deploy</code>: deploy and change spaces</label>\
         <label><input type=\"checkbox\" name=\"run\" value=\"on\"> \
         <code>run</code>: start and cancel runs</label>{admin}</fieldset>\
         <label for=\"space\">Only for the space (optional; limits <code>deploy</code> and \
         <code>run</code>)</label>\
         <input id=\"space\" name=\"space\">\
         <label for=\"expires\">Expires after</label>\
         <select id=\"expires\" name=\"expires\">{options}</select>{proof}\
         <button type=\"submit\">Create the token</button></form>"
    )
}

/// What a page that makes a token shows in place of its proof, by how the
/// account proves who it is (DB-17, DB-18): the form with the field for
/// the proof (`form` is given that field's HTML), a button to sign in again
/// at the provider, or the command line's way. `to` says which page the
/// sign-in again comes back to: `tokens` or `connect`.
pub(super) async fn proof_section(
    app: &App,
    p: &Principal,
    to: &str,
    form: impl Fn(&str) -> String,
) -> String {
    let way = match app.auth.fresh_way(&p.user).await {
        Ok(way) => way,
        Err(_) => {
            return "<p class=\"state\">The Hub could not check how you prove who you are just \
                    now. Reload the page to try again.</p>"
                .to_owned();
        }
    };
    let password = |what: &str| {
        format!(
            "<label for=\"password\">{what}</label>\
             <input id=\"password\" name=\"password\" type=\"password\" \
             autocomplete=\"current-password\" required>"
        )
    };
    match way {
        FreshWay::Password => format!(
            "<p>Making a token asks for your password again.</p>{}",
            form(&password("Your password"))
        ),
        FreshWay::HostPassword(name) => format!(
            "<p>Making a token asks for the password of your host account again.</p>{}",
            form(&password(&format!(
                "The password of your host account <code>{}</code>",
                escape(&name)
            )))
        ),
        FreshWay::Provider(name) if p.has_fresh_session_proof(app.auth.now()) => format!(
            "<p>You signed in again at {} a moment ago. This form works for five \
             minutes after that.</p>{}",
            escape(&name),
            form("")
        ),
        FreshWay::Provider(name) => format!(
            "<p>Making a token needs a sign-in at {} within the last five minutes.</p>\
             <form method=\"post\" action=\"{SIGN_IN_AGAIN_ROUTE}\">\
             <input type=\"hidden\" name=\"to\" value=\"{to}\">\
             <button type=\"submit\">Sign in again at {}</button></form>",
            escape(&name),
            escape(&name)
        ),
        FreshWay::Cannot => format!(
            "<p class=\"state\">This account cannot make a token on this page. It signs \
             in with a provider that cannot show the Hub that you signed in just now, or the \
             operator has not set the Hub to ask it to.</p>{CLI_WAY}"
        ),
    }
}

/// The section that makes a token.
async fn create_section(app: &App, p: &Principal) -> String {
    let admin = openseat_auth::access::holds_admin(&p.subject());
    format!(
        "<h2>Make a token</h2>{}",
        proof_section(app, p, "tokens", |proof| create_form(app, admin, proof)).await
    )
}

async fn render(
    app: &App,
    ctx: &Ctx,
    p: &Principal,
    status: StatusCode,
    note: Note<'_>,
) -> Response {
    let tokens = app.auth.list_tokens(p, None).await;
    let mut body = listed(tokens.as_deref(), app.auth.now());
    body.push_str(&create_section(app, p).await);
    body.push_str(&back());
    plain(app, ctx, status, note, &body)
}

pub async fn show(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    render(&app, &ctx, &p, StatusCode::OK, Note::None).await
}

#[derive(Deserialize)]
pub struct CreateForm {
    label: String,
    expires: u32,
    #[serde(default)]
    read: String,
    #[serde(default)]
    deploy: String,
    #[serde(default)]
    run: String,
    #[serde(default)]
    admin: String,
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

impl CreateForm {
    /// The scopes the form asks for, or why it asks for none that can be.
    fn scopes(&self) -> Result<Vec<TokenScope>, &'static str> {
        let space = self.space.trim();
        let space = if space.is_empty() {
            None
        } else {
            Some(
                space
                    .parse::<SpaceName>()
                    .map_err(|_| "That is not a space's name.")?,
            )
        };
        let mut scopes = Vec::new();
        if !self.read.is_empty() {
            scopes.push(TokenScope::Read);
        }
        if !self.deploy.is_empty() {
            scopes.push(TokenScope::Deploy {
                space: space.clone(),
            });
        }
        if !self.run.is_empty() {
            scopes.push(TokenScope::Run { space });
        }
        if !self.admin.is_empty() {
            scopes.push(TokenScope::Admin);
        }
        if scopes.is_empty() {
            return Err("Choose at least one scope.");
        }
        Ok(scopes)
    }
}

async fn refuse(app: &App, ctx: &Ctx, p: &Principal, status: StatusCode, note: &str) -> Response {
    render(app, ctx, p, status, Note::Error(note)).await
}

pub async fn create(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    HostTransport(transport): HostTransport,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    if !expiries(&app).contains(&form.expires) {
        return refuse(
            &app,
            &ctx,
            &p,
            StatusCode::BAD_REQUEST,
            "Choose one of the expiries offered.",
        )
        .await;
    }
    if form.label.trim().len() > MAX_LABEL_BYTES {
        return refuse(
            &app,
            &ctx,
            &p,
            StatusCode::BAD_REQUEST,
            "The label is too long: at most 200 bytes, as many letters of plain ASCII and \
             fewer of others.",
        )
        .await;
    }
    let scopes = match form.scopes() {
        Ok(scopes) => scopes,
        Err(why) => return refuse(&app, &ctx, &p, StatusCode::BAD_REQUEST, why).await,
    };
    let password = (!form.password.is_empty()).then_some(form.password.as_str());
    let proof = match app
        .auth
        .prove_fresh(&p, password, ctx.client, transport)
        .await
    {
        Ok(proof) => proof,
        Err(e) => return refuse(&app, &ctx, &p, status_of(e.code), &e.message).await,
    };
    let made = app
        .auth
        .create_token_proved(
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
        Err(e) => return refuse(&app, &ctx, &p, status_of(e.code), &e.message).await,
    };
    let scopes: Vec<String> = issued.scopes.iter().map(ToString::to_string).collect();
    let body = format!(
        "<p>This is the token. It is shown only now: copy it.</p>\
         <p><code class=\"value\">{}</code></p>\
         <dl><dt>Label</dt><dd>{}</dd><dt>Scopes</dt><dd>{}</dd><dt>Expires</dt><dd>{}</dd></dl>\
         <p>Use it as <code>Authorization: Bearer &lt;the token&gt;</code>, or give it to \
         <code>openseat</code> in <code>OPENSEAT_TOKEN</code>.</p>\
         <p><a class=\"choice\" href=\"{TOKENS_ROUTE}\">Back to your tokens</a></p>",
        escape(&issued.value),
        escape(&issued.token.label),
        escape(&scopes.join(" ")),
        shown_time(issued.token.expires_at),
    );
    plain(&app, &ctx, StatusCode::CREATED, Note::None, &body)
}

pub async fn revoke(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let Ok(id) = id.parse::<TokenId>() else {
        return redirect(StatusCode::SEE_OTHER, TOKENS_ROUTE);
    };
    // Only the user's own tokens, which the page lists: not another
    // user's, which an administrator could revoke through the API.
    let own = match app.auth.list_tokens(&p, None).await {
        Ok(own) => own,
        // A list that could not be read must not make the revoke do
        // nothing without a word.
        Err(e) => {
            return render(&app, &ctx, &p, status_of(e.code), Note::Error(&e.message)).await;
        }
    };
    if own.iter().any(|t| t.id == id)
        && let Err(e) = app.auth.revoke_token(&p, id).await
    {
        return render(&app, &ctx, &p, status_of(e.code), Note::Error(&e.message)).await;
    }
    redirect(StatusCode::SEE_OTHER, TOKENS_ROUTE)
}

/// Sends a person whose provider gives a fresh sign-in to sign in again
/// there, and back to the form. A page with a link, since a browser applies
/// a form's policy to the redirects that follow it.
#[derive(Deserialize)]
pub struct AgainForm {
    /// The page to come back to: `connect`, else the tokens page.
    #[serde(default)]
    to: String,
}

pub async fn sign_in_again(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Form(form): Form<AgainForm>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in();
    };
    let back_to = if form.to == "connect" {
        super::connect_tokens::NEW_ROUTE
    } else {
        TOKENS_ROUTE
    };
    let start = match app
        .auth
        .begin_fresh_sign_in(&p.user, back_to, ctx.client)
        .await
    {
        Ok(Some(start)) => start,
        // No such provider: the page itself says what the account can do.
        Ok(None) => return redirect(StatusCode::SEE_OTHER, back_to),
        Err(e) => return render(&app, &ctx, &p, status_of(e.code), Note::Error(&e.message)).await,
    };
    let Some(cookie) = app.auth.cookies().start(&start, ctx.https) else {
        let error = Error::new(
            ErrorCode::RequestInvalid,
            "This Hub was reached over plain HTTP, where it sets no cookies. Use its https \
             address.",
        );
        return render(
            &app,
            &ctx,
            &p,
            status_of(error.code),
            Note::Error(&error.message),
        )
        .await;
    };
    let body = format!(
        "<p>Sign in again at your provider; you come back to the form, and can make the \
         token for five minutes after that.</p>\
         <a class=\"choice\" href=\"{}\">Continue to sign in again</a>{}",
        escape(&start.redirect),
        back()
    );
    let mut response = plain(&app, &ctx, StatusCode::OK, Note::None, &body);
    add_cookie(&mut response, Some(cookie));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::id::UserId;

    fn token(label: &str, form: TokenForm, expires_at: i64, used: Option<i64>) -> Token {
        Token {
            id: TokenId::new(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            user_id: UserId::new(),
            hash: String::new(),
            scopes: vec!["read".to_owned()],
            expires_at,
            last_used_at: used,
            label: label.to_owned(),
            interactive: false,
            signed_in_at: None,
            form,
        }
    }

    #[test]
    fn the_list_shows_live_tokens_of_both_forms_with_last_use_and_escapes_labels() {
        let now = 1_800_000_000_000;
        let tokens = [
            token("<b>ci</b>", TokenForm::Hub, now + DAY_MS, Some(now - 1000)),
            token("rstudio", TokenForm::Connect, now + DAY_MS, None),
            token("gone", TokenForm::Hub, now, None),
        ];
        let html = listed(Ok(&tokens), now);
        assert!(
            html.contains("&lt;b&gt;ci&lt;/b&gt;") && !html.contains("<b>"),
            "{html}"
        );
        assert!(html.contains("rstudio") && !html.contains("gone"), "{html}");
        assert!(html.contains("<dt>Last used</dt><dd>Never</dd>"), "{html}");
        assert!(html.contains("Posit Connect"), "{html}");
        let error = Error::new(ErrorCode::StorageDatabaseUnavailable, "down");
        let html = listed(Err(&error), now);
        assert!(html.contains("could not be read") && !html.contains("You have none"));
        assert!(listed(Ok(&tokens[2..]), now).contains("You have none"));
    }

    fn form(read: &str, deploy: &str, space: &str) -> CreateForm {
        CreateForm {
            label: "x".to_owned(),
            expires: 30,
            read: read.to_owned(),
            deploy: deploy.to_owned(),
            run: String::new(),
            admin: String::new(),
            space: space.to_owned(),
            password: String::new(),
        }
    }

    #[test]
    fn the_scopes_of_the_form_follow_the_boxes_and_the_space() {
        assert_eq!(form("on", "", "").scopes(), Ok(vec![TokenScope::Read]));
        let one = "sales".parse::<SpaceName>().unwrap();
        assert_eq!(
            form("", "on", " sales ").scopes(),
            Ok(vec![TokenScope::Deploy { space: Some(one) }])
        );
        assert!(form("", "", "").scopes().is_err());
        assert!(form("on", "", "Not A Name").scopes().is_err());
    }
}
