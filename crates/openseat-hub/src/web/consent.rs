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
use openseat_store::model::{self, Connection, Galaxy, Grant, Owner, Space};
use openseat_store::repo::{
    AccessRepo, AddressRepo, GalaxyRepo, GroupRepo, IntegrationRepo, RoleRepo, SpaceRepo,
    StoreError, UserRepo,
};
use openseat_types::api::encode_segment;
use openseat_types::api::hub_socket::{
    AttachedAs, CONNECT_PAGE_PATH, HANDED_OUT_SENTENCE, return_path_problem,
};
use openseat_types::api::integrations::{ACCOUNT_PAGE_PATH, ConnectionState};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{AddressId, GalaxyId, GrantId, GroupId, SpaceId, UserId};
use openseat_types::permissions::{Perm, PermSet};
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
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
    /// Who the page said controls the space, as [`Controlled::mark`] writes
    /// it.
    #[serde(default)]
    control: Option<String>,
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
    if matches!(space.owner, Owner::Unknown) {
        return Err(crate::api::changed_elsewhere(&space));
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

/// Whether a grant is still what the viewer agreed to: the account, the
/// scopes, the owner and, for a galaxy, its control revision now. The one
/// place that decides it.
pub(crate) fn grant_holds(
    grant: &Grant,
    connection: &Connection,
    space: &Space,
    galaxy: Option<&Galaxy>,
) -> bool {
    let control = match (space.owner, galaxy) {
        (Owner::User(_), _) => None,
        (Owner::Galaxy(id), Some(galaxy)) if galaxy.id == id => Some(galaxy.control_revision),
        // Who controls the space is not known.
        (Owner::Galaxy(_) | Owner::Unknown, _) => return false,
    };
    grant.account_id == connection.account_id
        && same_scopes(&grant.granted_scopes, &connection.granted_scopes)
        && grant.owner == space.owner
        && grant.control_revision == control
}

fn same_scopes(a: &[String], b: &[String]) -> bool {
    let set = |scopes: &[String]| scopes.iter().cloned().collect::<BTreeSet<_>>();
    set(a) == set(b)
}

/// The owning principal of a space, as the page names it and a grant holds
/// it.
enum Controlled {
    By(UserId),
    ByGalaxy(Box<Galaxy>),
}

impl Controlled {
    async fn of(app: &App, space: &Space) -> Result<Controlled, Error> {
        match space.owner {
            Owner::User(id) => Ok(Controlled::By(id)),
            Owner::Galaxy(id) => match app.store.galaxy(id).await.map_err(Error::from)? {
                Some(galaxy) => Ok(Controlled::ByGalaxy(Box::new(galaxy))),
                None => Err(refusal(
                    ErrorCode::IntegrationUnavailable,
                    "The Hub cannot say who controls this space now; try again in a moment.",
                )),
            },
            Owner::Unknown => Err(crate::api::changed_elsewhere(space)),
        }
    }

    fn control_revision(&self) -> Option<i64> {
        match self {
            Controlled::By(_) => None,
            Controlled::ByGalaxy(galaxy) => Some(galaxy.control_revision),
        }
    }

    /// What the form carries, so that nobody agrees to other controllers
    /// than the page showed.
    fn mark(&self) -> String {
        match self {
            Controlled::By(id) => format!("user:{id}"),
            Controlled::ByGalaxy(galaxy) => {
                format!("galaxy:{}:{}", galaxy.id, galaxy.control_revision)
            }
        }
    }
}

/// Whether who holds these permissions in a space controls its code (GX-62):
/// the settings hold the command that starts it, and its secrets reach the
/// program as its environment.
fn controls_code(perms: PermSet) -> bool {
    [
        Perm::SpaceDeploy,
        Perm::SpaceSettingsEdit,
        Perm::SpaceSecretsEdit,
    ]
    .into_iter()
    .any(|perm| perms.contains(perm))
}

/// Who besides the owner controls what the space does (B11): the people
/// and the groups whose rules let them, and the Hub's administrators. An
/// error is an error: the page is not shown with fewer names than there are.
struct Controllers {
    people: Vec<Named>,
    /// The accounts whose rule is bound to the galaxy and which are no
    /// members of it now: the rule counts again when they return, and a
    /// return by a group asks nobody again (DL-11).
    left: Vec<Named>,
    groups: Vec<String>,
    administrators: Count,
}

/// An account by its name. One that is disabled can do nothing now, and is
/// told all the same: nobody is asked again when it is enabled.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Named {
    name: String,
    disabled: bool,
}

/// How many accounts there are, the disabled ones among them.
#[derive(Default)]
struct Count {
    all: usize,
    disabled: usize,
}

impl Count {
    fn add(&mut self, disabled: bool) {
        self.all += 1;
        self.disabled += usize::from(disabled);
    }

    /// What follows the number where some are disabled.
    fn disabled_now(&self) -> String {
        match (self.all, self.disabled) {
            (_, 0) => String::new(),
            (1, _) => ", disabled now".to_owned(),
            (_, n) => format!(", {n} of them disabled now"),
        }
    }
}

/// One galaxy role whose holders control the code of the galaxy's spaces.
struct RoleHolders {
    role: String,
    people: Count,
    groups: Vec<String>,
}

/// The members of the galaxy that control the code of its spaces, by their
/// role. An account that is disabled holds nothing now, and is counted and
/// told apart: nobody is asked again when it is enabled.
/// Read after the galaxy, whose control revision is then not newer than what
/// is shown.
async fn galaxy_controllers(app: &App, galaxy: &Galaxy) -> Result<Vec<RoleHolders>, Error> {
    let roles = app.auth.roles()?;
    let members = app
        .store
        .galaxy_members(galaxy.id)
        .await
        .map_err(Error::from)?;
    let users = app.store.list_users().await.map_err(Error::from)?;
    let disabled: HashSet<UserId> = users.iter().filter(|u| u.disabled).map(|u| u.id).collect();
    let mut found: BTreeMap<String, RoleHolders> = BTreeMap::new();
    for member in members {
        let role = roles.galaxy(&member.role);
        // A role this node does not know may let its holders do anything.
        if role.is_some_and(|r| !controls_code(r.space_perms)) {
            continue;
        }
        let name = role.map_or_else(|| member.role.clone(), |r| r.name.clone());
        let holders = found
            .entry(member.role.clone())
            .or_insert_with(|| RoleHolders {
                role: name,
                people: Count::default(),
                groups: Vec::new(),
            });
        match member.principal {
            RulePrincipal::User(id) => holders.people.add(disabled.contains(&id)),
            RulePrincipal::Group(id) => holders.groups.push(group_name(app, id).await?),
        }
    }
    let mut found: Vec<RoleHolders> = found.into_values().collect();
    for holders in &mut found {
        holders.groups.sort();
    }
    found.sort_by(|a, b| a.role.cmp(&b.role));
    Ok(found)
}

/// Makes sure that this node knows the roles as they are stored now: a role
/// changed on another node would be shown as it was.
async fn know_the_roles(app: &App) -> Result<(), Error> {
    let stored = app.store.access_revision().await.map_err(Error::from)?;
    app.auth.roles_changed(stored).await
}

async fn group_name(app: &App, id: GroupId) -> Result<String, Error> {
    let group = app.store.group(id).await.map_err(Error::from)?;
    Ok(group.map_or_else(|| id.to_string(), |g| g.name.to_string()))
}

/// Whether the account of a rule that is bound to the galaxy is a member of
/// it: the rule counts only then.
async fn is_member(app: &App, id: UserId, galaxy: Option<GalaxyId>) -> Result<bool, Error> {
    let held = app
        .store
        .galaxy_roles_of_user(id)
        .await
        .map_err(Error::from)?;
    Ok(held.iter().any(|(of, _)| Some(*of) == galaxy))
}

async fn controllers(app: &App, space: &Space) -> Result<Controllers, Error> {
    let rules = app
        .store
        .list_access_rules(space.id)
        .await
        .map_err(Error::from)?;
    let mut people = Vec::new();
    let mut groups = Vec::new();
    let mut left = Vec::new();
    // By what the role of a rule holds, and not by its name.
    let roles = app.auth.roles()?;
    for rule in rules
        .iter()
        .filter(|r| controls_code(roles.set_of_rule_role(r.role)))
    {
        match rule.principal {
            RulePrincipal::User(id) if space.owner.is_user(id) => {}
            RulePrincipal::User(id)
                if rule.galaxy_bound && !is_member(app, id, space.owner.galaxy()).await? =>
            {
                left.push(named(app, id).await?);
            }
            RulePrincipal::User(id) => people.push(named(app, id).await?),
            RulePrincipal::Group(id) => groups.push(group_name(app, id).await?),
        }
    }
    people.sort();
    left.sort();
    groups.sort();
    // The accounts that hold `admin`, or do once they are enabled again,
    // directly or through a group whose role the snapshot gives.
    let mut administrators = Count::default();
    for mut user in app.store.list_users().await.map_err(Error::from)? {
        let disabled = std::mem::take(&mut user.disabled);
        if app.auth.user_holds_admin(&user).await? {
            administrators.add(disabled);
        }
    }
    Ok(Controllers {
        people,
        left,
        groups,
        administrators,
    })
}

/// The sentence of the consent page about who controls the space, as the
/// page shows it.
pub async fn controlled_sentence(app: &App, space: &Space) -> Result<String, Error> {
    let owner = Controlled::of(app, space).await?;
    control_shown(app, space, &owner).await
}

/// Who controls the space, as the page shows it.
async fn control_shown(app: &App, space: &Space, owner: &Controlled) -> Result<String, Error> {
    know_the_roles(app).await?;
    match owner {
        Controlled::By(id) => {
            let owner = named(app, *id).await?;
            Ok(controllers_sentence(
                &owner,
                &controllers(app, space).await?,
            ))
        }
        Controlled::ByGalaxy(galaxy) => {
            let by_role = galaxy_controllers(app, galaxy).await?;
            let by_rule = controllers(app, space).await?;
            Ok(galaxy_sentence(galaxy.name.as_str(), &by_role, &by_rule))
        }
    }
}

fn strong_list(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("<strong>{}</strong>", escape(n)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn accounts_list(accounts: &[Named]) -> String {
    let shown = accounts.iter().map(|account| {
        let disabled = if account.disabled {
            " (disabled now)"
        } else {
            ""
        };
        format!("<strong>{}</strong>{disabled}", escape(&account.name))
    });
    shown.collect::<Vec<_>>().join(", ")
}

fn people_count(n: usize) -> String {
    match n {
        1 => "1 person".to_owned(),
        n => format!("{n} people"),
    }
}

fn groups_listed(groups: &[String]) -> String {
    let count = match groups.len() {
        1 => "1 group".to_owned(),
        n => format!("{n} groups"),
    };
    format!("the members of {count}: {}", strong_list(groups))
}

/// Who controls a space of a galaxy, by where they have it from (GX-62).
fn galaxy_sentence(galaxy: &str, by_role: &[RoleHolders], by_rule: &Controllers) -> String {
    let mut sources = String::new();
    for holders in by_role {
        let mut parts = Vec::new();
        if holders.people.all > 0 {
            parts.push(people_count(holders.people.all) + &holders.people.disabled_now());
        }
        if !holders.groups.is_empty() {
            parts.push(groups_listed(&holders.groups));
        }
        sources.push_str(&format!(
            "<li>The galaxy role <strong>{}</strong>: {}</li>",
            escape(&holders.role),
            parts.join(", and ")
        ));
    }
    let mut rules = Vec::new();
    if !by_rule.people.is_empty() {
        let count = people_count(by_rule.people.len());
        rules.push(format!("{count}: {}", accounts_list(&by_rule.people)));
    }
    if !by_rule.groups.is_empty() {
        rules.push(groups_listed(&by_rule.groups));
    }
    if !rules.is_empty() {
        sources.push_str(&format!(
            "<li>The space's own rules: {}</li>",
            rules.join("; and ")
        ));
    }
    sources.push_str(&format!(
        "<li>The Hub's administrators ({}{})</li>",
        by_rule.administrators.all,
        by_rule.administrators.disabled_now()
    ));
    let mut left = String::new();
    if !by_rule.left.is_empty() {
        left = format!(
            "<p>By the space's own rules, not a member of the galaxy now, and may do the same \
             again if the account returns: {}</p>",
            accounts_list(&by_rule.left)
        );
    }
    format!(
        "<p>The space belongs to the galaxy <strong>{}</strong>, and not to one person. Whoever \
         may deploy or change its settings or secrets controls its code, and so what it does \
         with your account. These may:</p><ul>{sources}</ul>{left}<p>You are asked again when \
         the members or the roles of the galaxy change, and when the space gets another owner. \
         You are not asked again when the space's own rules or the members of a group change.</p>",
        escape(galaxy)
    )
}

/// The sentence of the consent page about who controls the space.
fn controllers_sentence(owner: &Named, c: &Controllers) -> String {
    let list = strong_list;
    let mut parts = Vec::new();
    match c.people.len() {
        0 => {}
        1 => parts.push(format!("1 other person: {}", accounts_list(&c.people))),
        n => parts.push(format!("{n} other people: {}", accounts_list(&c.people))),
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
        "<p>What the space does is controlled by its owner, {}, and by the \
         people the owner lets deploy or change its settings or secrets: {others}. The Hub's \
         administrators ({}{}) can change it too.</p><p>You are asked again when the space gets \
         another owner. You are not asked again when the rules of the space, a role or the \
         members of a group change.</p>",
        accounts_list(std::slice::from_ref(owner)),
        c.administrators.all,
        c.administrators.disabled_now()
    )
}

async fn named(app: &App, id: UserId) -> Result<Named, Error> {
    let user = app.store.user(id).await.map_err(Error::from)?;
    Ok(user.map_or_else(
        || Named {
            name: String::new(),
            disabled: false,
        },
        |user| Named {
            name: user.name,
            disabled: user.disabled,
        },
    ))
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
    let owner = match Controlled::of(&app, &checked.space).await {
        Ok(owner) => owner,
        Err(e) => return error_page(&app, &ctx, &e),
    };
    let controlled = match control_shown(&app, &checked.space, &owner).await {
        Ok(shown) => shown,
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
        "{}{}{}{}{}{}{}",
        hidden("space", &checked.space.id.to_string()),
        hidden("integration", &i.name),
        hidden("address", target.address.as_deref().unwrap_or("")),
        hidden("return", target.return_to.as_deref().unwrap_or("/")),
        hidden("account", &connection.account_id),
        hidden("generation", &connection.generation.to_string()),
        hidden("control", &owner.mark()),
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
            // Nor to other controllers than those: the space may have moved,
            // and the control of its galaxy may have changed. The store
            // compares the same once more as it writes.
            let owner = match Controlled::of(&app, &checked.space).await {
                Ok(owner) => owner,
                Err(e) => return error_page(&app, &ctx, &e),
            };
            if target.control != Some(owner.mark()) {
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
                control_revision: owner.control_revision(),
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
    use super::*;

    /// Each thing a grant was given for ends it alone, and a galaxy that
    /// cannot be read gives nothing.
    #[test]
    fn a_grant_holds_only_for_what_was_agreed_to() {
        use openseat_store::conformance;
        use openseat_store::conformance::integrations::{connection, grant_of, integration};
        let (account, github) = (conformance::user("vwr"), integration("github"));
        let user = account.id;
        let analytics = GalaxyId::new();
        let space = |owner| Space {
            owner,
            ..conformance::space("board", &account)
        };
        let galaxy = |id, control_revision| Galaxy {
            id,
            created_at: 0,
            updated_at: 0,
            revision: 1,
            name: "analytics".parse().unwrap(),
            title: String::new(),
            description: String::new(),
            settings: Default::default(),
            bounds: Default::default(),
            control_revision,
        };
        let connected = connection(&account, &github);
        let given = |owner, control_revision| Grant {
            account_id: connected.account_id.clone(),
            granted_scopes: connected.granted_scopes.clone(),
            owner,
            control_revision,
            ..grant_of(&account, &space(owner), &github)
        };
        let (person, team) = (Owner::User(user), Owner::Galaxy(analytics));
        let now = galaxy(analytics, 7);
        let holds = |grant: &Grant, owner, galaxy: Option<&Galaxy>| {
            grant_holds(grant, &connected, &space(owner), galaxy)
        };
        assert!(holds(&given(person, None), person, None));
        assert!(holds(&given(team, Some(7)), team, Some(&now)));
        for (grant, owner, galaxy, why) in [
            (given(team, Some(6)), team, Some(&now), "an older control"),
            (given(team, Some(8)), team, Some(&now), "a newer control"),
            (given(team, None), team, Some(&now), "no control"),
            (given(team, Some(7)), team, None, "no galaxy"),
            (
                given(team, Some(7)),
                team,
                Some(&galaxy(GalaxyId::new(), 7)),
                "another galaxy",
            ),
            (given(person, Some(7)), team, Some(&now), "moved in"),
            (given(team, None), person, None, "moved out"),
            (given(team, Some(7)), person, Some(&now), "moved out"),
            (given(person, Some(7)), person, None, "a control of nobody"),
            (
                given(Owner::User(UserId::new()), None),
                person,
                None,
                "another person",
            ),
            (
                given(Owner::Unknown, None),
                Owner::Unknown,
                None,
                "an unknown owner",
            ),
        ] {
            assert!(!holds(&grant, owner, galaxy), "{why}");
        }
        let other = Grant {
            account_id: "another".into(),
            ..given(team, Some(7))
        };
        assert!(!holds(&other, team, Some(&now)));
        let more = Grant {
            granted_scopes: vec!["everything".into()],
            ..given(team, Some(7))
        };
        assert!(!holds(&more, team, Some(&now)));
    }

    #[test]
    fn the_controllers_of_a_galaxys_space_are_told_by_source() {
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let account = |name: &str, disabled| Named {
            name: name.to_owned(),
            disabled,
        };
        let by_role = [
            RoleHolders {
                role: "lead<b>".into(),
                people: Count {
                    all: 12,
                    disabled: 2,
                },
                groups: names(&["crew", "team"]),
            },
            RoleHolders {
                role: "owner".into(),
                people: Count::default(),
                groups: names(&["ops"]),
            },
        ];
        let by_rule = Controllers {
            people: vec![account("bob", false), account("d<a>n", true)],
            left: vec![account("e<v>e", true)],
            groups: names(&["ci"]),
            administrators: Count {
                all: 3,
                disabled: 1,
            },
        };
        let said = galaxy_sentence("analytics", &by_role, &by_rule);
        for part in [
            "<li>The galaxy role <strong>lead&lt;b&gt;</strong>: 12 people, 2 of them disabled \
             now, and the members of 2 groups: <strong>crew</strong>, <strong>team</strong></li>",
            "<li>The galaxy role <strong>owner</strong>: the members of 1 group: \
             <strong>ops</strong></li>",
            "<li>The space's own rules: 2 people: <strong>bob</strong>, \
             <strong>d&lt;a&gt;n</strong> (disabled now); and the members of 1 group: \
             <strong>ci</strong></li>",
            "<li>The Hub's administrators (3, 1 of them disabled now)</li></ul>",
            "may do the same again if the account returns: <strong>e&lt;v&gt;e</strong> \
             (disabled now)</p>",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
    }

    /// Each of the three alone, and no other permission of a space.
    #[test]
    fn who_controls_the_code_holds_one_of_three() {
        for perm in Perm::ALL {
            let one = matches!(
                perm,
                Perm::SpaceDeploy | Perm::SpaceSettingsEdit | Perm::SpaceSecretsEdit
            );
            assert_eq!(controls_code(PermSet::of(&[perm])), one, "{perm:?}");
        }
    }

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
