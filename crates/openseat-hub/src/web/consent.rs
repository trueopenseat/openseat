//! The connect page of a space, the consent page and withdrawing a grant
//! (stage 2b §5 and §6).
//!
//! An application sends a viewer to `GET /auth/connect` with the address
//! the Hub gave it on the Hub socket. The page trusts nothing in that
//! address: it checks the user, the space, the attachment, the address
//! and `return` itself, and a form posted from it is checked again.

use super::account::{connect_form_then, signed_in};
use super::{Note, SIGNIN_PATH, escape, page, redirect, status_of};
use crate::api::Ctx;
use crate::state::App;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_store::model::Principal as RulePrincipal;
use openseat_store::model::{self, Space};
use openseat_store::repo::{
    AccessRepo, AddressRepo, GroupRepo, IntegrationRepo, SpaceRepo, StoreError, UserRepo,
};
use openseat_types::api::encode_segment;
use openseat_types::api::hub_socket::{
    AttachedAs, CONNECT_PAGE_PATH, HANDED_OUT_SENTENCE, return_path_problem,
};
use openseat_types::api::integrations::{ACCOUNT_PAGE_PATH, ConnectionState};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{AddressId, GrantId, SpaceId, UserId};
use openseat_types::permissions::Perm;
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::sync::Arc;

pub const CONNECT_ROUTE: &str = CONNECT_PAGE_PATH;
pub const CONSENT_ROUTE: &str = "/auth/consent";
pub const WITHDRAW_ROUTE: &str = "/auth/grants/{id}/withdraw";

/// The sentence of the consent page about what the space can do.
pub const SCOPES_SENTENCE: &str =
    "This space will be able to do everything these scopes allow, as you.";

/// What the connect page and the consent form name.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Target {
    #[serde(default)]
    space: String,
    #[serde(default)]
    integration: String,
    #[serde(default)]
    address: Option<String>,
    #[serde(default, rename = "return")]
    return_to: Option<String>,
    /// The consent form's choice: `agree` or `decline`.
    #[serde(default)]
    decision: Option<String>,
    /// What the consent page showed: the connection's account and its
    /// generation, which changes whenever its tokens or scopes do. The
    /// form is refused if either changed since.
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    generation: Option<i64>,
}

/// What the target names, once checked.
struct Checked {
    space: Space,
    integration: model::Integration,
    /// Where the browser goes back to: the address and `return`.
    back: String,
    /// The connect page itself, for a flow to come back to.
    here: String,
}

fn refusal(code: ErrorCode, message: impl Into<String>) -> Error {
    Error::new(code, message)
}

fn not_allowed() -> Error {
    // One answer for a space that does not exist and one the user may not
    // open, as the API gives.
    refusal(
        ErrorCode::RequestNotFound,
        "There is no space you may open at this address.",
    )
}

/// Checks the target against the store and the signed-in user.
async fn check(app: &App, p: &Principal, target: &Target) -> Result<Checked, Error> {
    let space_id: SpaceId = target.space.parse().map_err(|_| not_allowed())?;
    let space = app
        .store
        .space(space_id)
        .await
        .map_err(Error::from)?
        .ok_or_else(not_allowed)?;
    match app.auth.cache().user_may_open(p.user.id, space.id).await {
        Some(true) => {}
        Some(false) => return Err(not_allowed()),
        None => {
            return Err(refusal(
                ErrorCode::IntegrationUnavailable,
                "The Hub cannot decide your access now; try again in a moment.",
            ));
        }
    }
    let not_attached = || {
        refusal(
            ErrorCode::IntegrationNotAttached,
            format!(
                "Space `{}` does not use this integration for its viewers.",
                space.name
            ),
        )
    };
    let integration = app
        .store
        .integration_by_name(&target.integration)
        .await
        .map_err(Error::from)?
        .ok_or_else(not_attached)?;
    match app
        .store
        .attachment(space.id, integration.id)
        .await
        .map_err(Error::from)?
    {
        Some(a) if a.attached_as == AttachedAs::Viewer => {}
        _ => return Err(not_attached()),
    }
    // B12, as it holds now.
    if let Some(why) = crate::api::attachments::viewer_attachment_problem(app, &space)
        .await
        .map_err(Error::from)?
    {
        let mut why = why;
        if let Some(first) = why.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        return Err(refusal(
            ErrorCode::IntegrationNotAttached,
            format!("{why}."),
        ));
    }
    let return_to = target.return_to.as_deref().unwrap_or("/");
    if let Some(why) = return_path_problem(return_to) {
        return Err(refusal(
            ErrorCode::RequestInvalid,
            format!("The address to return to cannot be used: {why}."),
        ));
    }
    let base = match target.address.as_deref().filter(|a| !a.is_empty()) {
        Some(text) => {
            let wrong = || {
                refusal(
                    ErrorCode::RequestInvalid,
                    format!("The address is not one of space `{}`.", space.name),
                )
            };
            let id: AddressId = text.parse().map_err(|_| wrong())?;
            let address = app
                .store
                .address(id)
                .await
                .map_err(Error::from)?
                .filter(|a| a.space_id == space.id)
                .ok_or_else(wrong)?;
            app.deployer
                .config()
                .address_url(&address.value, address.kind)
        }
        None => app.deployer.primary_url(&space).await?,
    };
    let back = format!("{}{}", base.trim_end_matches('/'), return_to);
    let mut here = format!(
        "{CONNECT_ROUTE}?space={}&integration={}",
        space.id,
        encode_segment(&integration.name)
    );
    if let Some(address) = target.address.as_deref().filter(|a| !a.is_empty()) {
        here.push_str(&format!("&address={}", encode_segment(address)));
    }
    here.push_str(&format!("&return={}", encode_segment(return_to)));
    Ok(Checked {
        space,
        integration,
        back,
        here,
    })
}

/// A page that cannot be framed, whatever a policy says.
fn unframed(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn error_page(app: &App, ctx: &Ctx, error: &Error) -> Response {
    unframed(page(
        app,
        ctx,
        status_of(error.code),
        "Cannot connect",
        Note::Error(&error.message),
        &format!("<p><a class=\"choice\" href=\"{ACCOUNT_PAGE_PATH}\">Your account</a></p>"),
    ))
}

fn to_sign_in(here: &str) -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(here)),
    )
}

/// Who besides the owner controls what the space does (B11): the people
/// and the groups that rules name as collaborators or owners, and the
/// Hub's administrators. An error is an error: the page is not shown
/// with fewer names than there are.
struct Controllers {
    people: Vec<String>,
    groups: Vec<String>,
    administrators: usize,
}

async fn controllers(app: &App, space: &Space) -> Result<Controllers, Error> {
    let rules = app
        .store
        .list_access_rules(space.id)
        .await
        .map_err(Error::from)?;
    let mut people = Vec::new();
    let mut groups = Vec::new();
    // Who may deploy to the space by a rule: the rules whose role holds
    // `space.deploy` (not the rules by their name).
    let roles = app.auth.roles()?;
    for rule in rules
        .iter()
        .filter(|r| roles.set_of_rule_role(r.role).contains(Perm::SpaceDeploy))
    {
        match rule.principal {
            RulePrincipal::User(id) if space.owner.is_user(id) => {}
            RulePrincipal::User(id) => people.push(user_name(app, id).await),
            RulePrincipal::Group(id) => {
                let group = app.store.group(id).await.map_err(Error::from)?;
                groups.push(group.map_or_else(|| id.to_string(), |g| g.name.to_string()));
            }
        }
    }
    people.sort();
    groups.sort();
    // The enabled accounts that hold `admin`, directly or through a group
    // whose role the snapshot gives.
    let mut administrators = 0;
    for user in app.store.list_users().await.map_err(Error::from)? {
        if !user.disabled && app.auth.user_holds_admin(&user).await? {
            administrators += 1;
        }
    }
    Ok(Controllers {
        people,
        groups,
        administrators,
    })
}

/// The sentence of the consent page about who controls the space, as the
/// page shows it.
pub async fn controlled_sentence(app: &App, space: &Space) -> Result<String, Error> {
    let owner = user_name(app, personal_owner(space)?).await;
    let controllers = controllers(app, space).await?;
    Ok(controllers_sentence(&owner, &controllers))
}

/// The sentence of the consent page about who controls the space.
fn controllers_sentence(owner: &str, c: &Controllers) -> String {
    let list = |names: &[String]| {
        names
            .iter()
            .map(|n| format!("<strong>{}</strong>", escape(n)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut parts = Vec::new();
    match c.people.len() {
        0 => {}
        1 => parts.push(format!("1 other person: {}", list(&c.people))),
        n => parts.push(format!("{n} other people: {}", list(&c.people))),
    }
    match c.groups.len() {
        0 => {}
        1 => parts.push(format!("the members of 1 group: {}", list(&c.groups))),
        n => parts.push(format!("the members of {n} groups: {}", list(&c.groups))),
    }
    let others = if parts.is_empty() {
        "nobody besides the owner".to_owned()
    } else {
        parts.join("; and ")
    };
    format!(
        "<p>What the space does is controlled by its owner, <strong>{}</strong>, and by the \
         people the owner lets deploy: {others}. The Hub's administrators ({}) can change \
         it too.</p>",
        escape(owner),
        c.administrators
    )
}

/// The account that controls the space as its owner. The page cannot say
/// who controls a space that no account owns, so nobody is asked to agree.
fn personal_owner(space: &Space) -> Result<UserId, Error> {
    // GX0: A5.
    space
        .owner
        .user()
        .ok_or_else(|| crate::api::owned_elsewhere(space))
}

async fn user_name(app: &App, id: UserId) -> String {
    crate::api::user_name(app, id).await
}

pub async fn show(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Query(target): Query<Target>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        // Back to this very page after signing in; `return` there is
        // checked by the sign-in page like any other.
        let mut here = format!("{CONNECT_ROUTE}?space={}", encode_segment(&target.space));
        here.push_str(&format!(
            "&integration={}",
            encode_segment(&target.integration)
        ));
        if let Some(a) = &target.address {
            here.push_str(&format!("&address={}", encode_segment(a)));
        }
        if let Some(r) = &target.return_to {
            here.push_str(&format!("&return={}", encode_segment(r)));
        }
        return to_sign_in(&here);
    };
    let checked = match check(&app, &p, &target).await {
        Ok(c) => c,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let i = &checked.integration;
    let connection = app.store.connection(p.user.id, i.id).await.ok().flatten();
    let Some(connection) = connection.filter(|c| c.state == ConnectionState::Ok) else {
        // Connecting first; the flow comes back here.
        let body = format!(
            "<p>Space <strong>{}</strong> asks to use your account at {}. You have no \
             working connection to {} yet.</p>{}\
             <p><a class=\"choice\" href=\"{}\">Not now, back to the space</a></p>",
            escape(checked.space.name.as_str()),
            escape(&i.display_name),
            escape(&i.display_name),
            connect_form_then(&i.name, "Connect", Some(&checked.here)),
            escape(&checked.back),
        );
        let targets = match app.integrations.service(i) {
            Ok(service) => vec![
                crate::config::space_host_sources(&app.config),
                service.authorize_origin(),
            ],
            Err(_) => vec![crate::config::space_host_sources(&app.config)],
        };
        return unframed(super::page_with_targets(
            &app,
            &ctx,
            StatusCode::OK,
            "Connect an account",
            Note::None,
            &body,
            &targets,
        ));
    };
    let owner = match personal_owner(&checked.space) {
        Ok(owner) => user_name(&app, owner).await,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let controllers = match controllers(&app, &checked.space).await {
        Ok(c) => c,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let scopes = if connection.granted_scopes.is_empty() {
        "<dd>none</dd>".to_owned()
    } else {
        connection
            .granted_scopes
            .iter()
            .map(|s| format!("<dd>{}</dd>", escape(s)))
            .collect()
    };
    let account: String = connection
        .account_name
        .chars()
        .take(openseat_integrations::SHOWN_NAME_LEN)
        .collect();
    let hidden = |name: &str, value: &str| {
        format!(
            "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
            escape(value)
        )
    };
    let fields = format!(
        "{}{}{}{}{}{}",
        hidden("space", &checked.space.id.to_string()),
        hidden("integration", &i.name),
        hidden("address", target.address.as_deref().unwrap_or("")),
        hidden("return", target.return_to.as_deref().unwrap_or("/")),
        hidden("account", &connection.account_id),
        hidden("generation", &connection.generation.to_string()),
    );
    let body = format!(
        "<p>Space <strong>{space}</strong> asks to use your account at {service}.</p>\
         {controlled}\
         <dl><dt>Your account at {service}</dt><dd class=\"claimed\">{account}</dd>\
         <dt>Scopes</dt>{scopes}</dl>\
         <p>{scopes_sentence}</p>\
         <p>You can withdraw this on your account page. {handed_out}</p>\
         <form method=\"post\" action=\"{CONSENT_ROUTE}\">{fields}\
         <button type=\"submit\" name=\"decision\" value=\"agree\">Agree</button>\
         <button type=\"submit\" name=\"decision\" value=\"decline\" class=\"deny\">Decline\
         </button></form>",
        space = escape(checked.space.name.as_str()),
        service = escape(&i.display_name),
        controlled = controllers_sentence(&owner, &controllers),
        account = escape(&account),
        scopes_sentence = escape(SCOPES_SENTENCE),
        handed_out = escape(HANDED_OUT_SENTENCE),
    );
    unframed(page(
        &app,
        &ctx,
        StatusCode::OK,
        "Let a space use your account",
        Note::None,
        &body,
    ))
}

pub async fn decide(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Form(target): Form<Target>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in(CONNECT_ROUTE);
    };
    let checked = match check(&app, &p, &target).await {
        Ok(c) => c,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let now = app.now();
    let i = &checked.integration;
    match target.decision.as_deref() {
        Some("agree") => {
            if let Err(e) = personal_owner(&checked.space) {
                return error_page(&app, &ctx, &e);
            }
            let connection = match app.store.connection(p.user.id, i.id).await {
                Ok(Some(c)) if c.state == ConnectionState::Ok => c,
                Ok(_) => {
                    return redirect(StatusCode::SEE_OTHER, &checked.here);
                }
                Err(e) => return error_page(&app, &ctx, &e.into()),
            };
            // The viewer agrees to what the page showed them, not to an
            // account or scopes that came in since: they are asked again.
            if target.account.as_deref() != Some(connection.account_id.as_str())
                || target.generation != Some(connection.generation)
            {
                return redirect(StatusCode::SEE_OTHER, &checked.here);
            }
            let grant = model::Grant {
                id: GrantId::new(),
                created_at: now,
                updated_at: now,
                revision: 1,
                user_id: p.user.id,
                space_id: checked.space.id,
                integration_id: i.id,
                account_id: connection.account_id.clone(),
                granted_scopes: connection.granted_scopes.clone(),
                owner: checked.space.owner,
                control_revision: None,
                granted_at: now,
                last_used_at: None,
            };
            match app.store.put_grant(&grant).await {
                Ok(()) => {}
                // Detached, disconnected or changed meanwhile: nothing is
                // stored, and the page is shown again as things are now.
                Err(StoreError::Conflict) => {
                    return redirect(StatusCode::SEE_OTHER, &checked.here);
                }
                Err(e) => return error_page(&app, &ctx, &e.into()),
            }
            app.events.record(
                Event::new("grant.created", now)
                    .space(checked.space.id)
                    .actor(p.user.id, Some(ctx.client))
                    .detail(serde_json::json!({
                        "integration": i.name,
                        "grant": grant.id.to_string(),
                        "scopes": grant.granted_scopes,
                    })),
            );
        }
        Some("decline") => {}
        _ => {
            return error_page(
                &app,
                &ctx,
                &refusal(ErrorCode::RequestInvalid, "Choose Agree or Decline."),
            );
        }
    }
    unframed(redirect(StatusCode::SEE_OTHER, &checked.back))
}

/// The grants on the account page, with a button to withdraw each.
pub async fn grants_section(app: &App, user: UserId) -> String {
    let grants = app.store.grants_of_user(user).await.unwrap_or_default();
    let mut body = String::from("<section><h2>Spaces that may use your accounts</h2>");
    if grants.is_empty() {
        body.push_str("<p class=\"state\">None.</p>");
    }
    for g in &grants {
        let shown = crate::api::attachments::grant_out(app, g).await;
        let Ok(shown) = shown else { continue };
        body.push_str(&format!(
            "<dl><dt>Space</dt><dd>{}</dd><dt>Owner</dt><dd>{}</dd><dt>Integration</dt>\
             <dd>{}</dd><dt>Account</dt><dd>{}</dd><dt>Last used</dt><dd>{}</dd></dl>\
             <form method=\"post\" action=\"/auth/grants/{}/withdraw\"><button type=\"submit\" \
             class=\"deny\">Withdraw</button></form>",
            escape(&shown.space),
            escape(&shown.owner),
            escape(&shown.integration),
            escape(&shown.account),
            shown
                .last_used_at
                .map_or_else(|| "never".to_owned(), |t| t.to_string()),
            g.id,
        ));
    }
    body.push_str(&format!("<p>{}</p></section>", escape(HANDED_OUT_SENTENCE)));
    body
}

pub async fn withdraw(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in(ACCOUNT_PAGE_PATH);
    };
    let Ok(id) = id.parse::<GrantId>() else {
        return redirect(StatusCode::SEE_OTHER, ACCOUNT_PAGE_PATH);
    };
    match app.store.grant_by_id(id).await {
        Ok(Some(g)) if g.user_id == p.user.id => {
            if let Ok(Some(g)) = app.store.delete_grant(id).await {
                app.events.record(
                    Event::new("grant.withdrawn", app.now())
                        .space(g.space_id)
                        .actor(p.user.id, Some(ctx.client))
                        .detail(serde_json::json!({ "grant": g.id.to_string() })),
                );
            }
        }
        Ok(_) => {}
        Err(e) => return error_page(&app, &ctx, &e.into()),
    }
    redirect(StatusCode::SEE_OTHER, ACCOUNT_PAGE_PATH)
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_next_page_is_only_a_connect_page_of_the_hub() {
        use super::super::account::next_page;
        assert!(next_page(Some("/auth/connect?space=x&integration=y")).is_some());
        for bad in [
            "/auth/connectx?space=x",
            "//evil.example/auth/connect?x",
            "/auth/account",
            "https://evil.example/auth/connect?x",
            "/auth/connect?x\n",
        ] {
            assert!(next_page(Some(bad)).is_none(), "{bad}");
        }
        assert!(next_page(None).is_none());
    }
}
