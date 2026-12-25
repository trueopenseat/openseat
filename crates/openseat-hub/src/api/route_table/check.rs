//! The check of a row: [`decide`] is a pure function of the need, the facts
//! about the caller and the place the request is about.

use super::{Dash, Need, READ_AS_ADMIN, Row, row_for};
use crate::api::{ApiError, ApiResult, Caller, Ctx, changed_elsewhere, forbidden, not_found};
use crate::state::App;
use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use openseat_auth::Principal;
use openseat_auth::access::{self, SpaceAccess};
use openseat_store::model::{AccessRule, Millis, Space};
use openseat_store::repo::{AccessRepo, SpaceRepo};
use openseat_types::api::Route;
use openseat_types::api::tokens::{ScopeEntry, TokenScope};
use openseat_types::id::{SpaceId, SpaceName};
use openseat_types::permissions::{Class, Perm, PermSet, RoleKind, ScopeGrant, seeded};
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What the decision reads about the caller.
pub struct Facts {
    /// The permissions held in the space, or none with no space.
    pub held: PermSet,
    /// The server permissions held.
    pub server: PermSet,
    /// What the credential's scopes give.
    pub grant: ScopeGrant,
    /// Whether the caller owns the space.
    pub is_owner: bool,
}

/// What the request is about.
#[derive(Clone, Copy)]
pub enum Where<'a> {
    /// The server, or an account: no space.
    Server,
    /// A space that is made by this request, under this name.
    Create(&'a SpaceName),
    /// A space that exists.
    Space(&'a SpaceName),
}

/// Why a request is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    NotHeld {
        owner: bool,
        perm: Perm,
    },
    Scope(Perm),
    Administrator(Perm),
    /// The account holds the permission; the token's scope does not cover it.
    AdminScope(Perm),
    Publisher,
    Tokens,
    OwnerOnly,
}

impl Refusal {
    /// The error of the refusal. The texts are those of the checks that the
    /// route table replaced.
    pub fn error(self, space: &str, what: &str) -> ApiError {
        match self {
            Refusal::NotFound => not_found(what),
            // The permission is named: a role an administrator made has no
            // name that tells what it allows (design, section 8).
            Refusal::NotHeld { perm, .. } => forbidden(format!(
                "You need the permission `{}` in space `{space}` to do this. Ask an owner of \
                 the space.",
                perm.name()
            )),
            Refusal::Scope(perm) => forbidden(format!(
                "Your token's scope does not cover `{}`. Make a token that has it.",
                perm.name()
            )),
            Refusal::Administrator(perm) => forbidden(format!(
                "You need the permission `{}` to do this. Ask an administrator.",
                perm.name()
            )),
            Refusal::AdminScope(perm) => forbidden(format!(
                "Your account holds `{0}`, but this token does not cover it. Sign in with \
                 `openseat login --admin`, or make a token with the entry `{0}`.",
                perm.name()
            )),
            Refusal::Publisher => forbidden(format!(
                "You need the permission `{}` to do this. Ask an administrator.",
                Perm::ServerSpacesCreate.name()
            )),
            Refusal::Tokens => forbidden(
                "This token cannot list, create or revoke tokens: it needs the scope `read`, \
                 `deploy` or `admin` for that. Sign in with `openseat login`.",
            ),
            Refusal::OwnerOnly => {
                forbidden(format!("Only the owner of space `{space}` can {what}."))
            }
        }
    }
}

/// Whether the seeded space role `collaborator` lacks the permission: the
/// refusal then says that an owner is needed.
fn owner_only(perm: Perm) -> bool {
    seeded(RoleKind::Space, "collaborator").is_some_and(|r| !r.perms.contains(perm))
}

fn opens(facts: &Facts, at: Where<'_>) -> Result<(), Refusal> {
    match at {
        Where::Space(_) if !facts.held.contains(Perm::SpaceOpen) => Err(Refusal::NotFound),
        _ => Ok(()),
    }
}

/// Whether the need is met, in the order of the checks it replaces: a space
/// the caller may not open does not exist for them, then what is held, then
/// what the credential's scopes give.
pub fn decide(need: Need, facts: &Facts, at: Where<'_>) -> Result<(), Refusal> {
    decide_with(need, facts, at, true)
}

/// [`decide`] up to the identity of the owner: for `OwnerPerson` the same
/// check without `OwnerOnly`. It is what `Caller::space` checks first, and
/// what the handler completes (`Caller::owner_person`). Any other need is
/// decided as [`decide`] does.
pub fn first_step(need: Need, facts: &Facts, at: Where<'_>) -> Result<(), Refusal> {
    decide_with(need, facts, at, false)
}

fn decide_with(need: Need, facts: &Facts, at: Where<'_>, identity: bool) -> Result<(), Refusal> {
    let name = match at {
        Where::Space(n) | Where::Create(n) => Some(n),
        Where::Server => None,
    };
    match need {
        Need::Open | Need::DashboardOnly => Ok(()),
        Need::Account(p) => {
            if (facts.server & facts.grant.covers(None)).contains(p) {
                Ok(())
            } else if p == Perm::AccountTokens {
                Err(Refusal::Tokens)
            } else {
                Err(Refusal::Scope(p))
            }
        }
        Need::Server(p) => {
            opens(facts, at)?;
            let creates = p == Perm::ServerSpacesCreate;
            if !facts.server.contains(p) {
                return Err(if creates {
                    Refusal::Publisher
                } else {
                    Refusal::Administrator(p)
                });
            }
            let covered = match at {
                Where::Create(n) => facts.grant.covers(Some(n)),
                _ => facts.grant.covers(None),
            };
            if covered.contains(p) {
                Ok(())
            } else {
                Err(if creates {
                    Refusal::Scope(p)
                } else {
                    Refusal::AdminScope(p)
                })
            }
        }
        Need::Space(p) => {
            let Where::Space(name) = at else {
                return Err(Refusal::NotFound);
            };
            opens(facts, at)?;
            if !facts.held.contains(p) {
                return Err(Refusal::NotHeld {
                    owner: owner_only(p),
                    perm: p,
                });
            }
            if !facts.grant.covers(Some(name)).contains(p) {
                return Err(Refusal::Scope(p));
            }
            Ok(())
        }
        Need::OwnerPerson { scope } => {
            let Where::Space(_) = at else {
                return Err(Refusal::NotFound);
            };
            opens(facts, at)?;
            if !facts.grant.covers(name).contains(scope) {
                return Err(Refusal::Scope(scope));
            }
            if identity && !facts.is_owner {
                return Err(Refusal::OwnerOnly);
            }
            Ok(())
        }
        Need::OwnerOrServer { space, server } => {
            let Where::Space(_) = at else {
                return Err(Refusal::NotFound);
            };
            opens(facts, at)?;
            let by_owner = facts.is_owner && facts.grant.covers(name).contains(space);
            let by_server = (facts.server & facts.grant.covers(None)).contains(server);
            if by_owner || by_server {
                Ok(())
            } else {
                Err(Refusal::OwnerOnly)
            }
        }
    }
}

/// A space the caller may act on, with its rules.
pub struct Granted {
    pub space: Space,
    pub rules: Vec<AccessRule>,
}

/// The row of the request that is being handled, and whether its check was
/// made. The layer puts it in the request; the `Caller` and its checks mark
/// it.
#[derive(Clone)]
pub struct RowMark {
    pub row: &'static Row,
    checked: Arc<AtomicBool>,
}

impl RowMark {
    pub(crate) fn new(row: &'static Row) -> Self {
        Self {
            row,
            checked: Arc::default(),
        }
    }

    pub(crate) fn mark(&self) {
        self.checked.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_checked(&self) -> bool {
        self.checked.load(Ordering::SeqCst)
    }
}

/// The error of a route that answered, or would answer, without its check.
pub(crate) fn unchecked(text: &str) -> ApiError {
    Error::new(ErrorCode::AccessUnchecked, text).into()
}

/// The layer of the router: it finds the row of the request by its method and
/// the template of its route, and gives it to the handler. A request whose
/// route has no row is refused, and its handler does not run.
pub async fn layer(
    State(table): State<&'static [Row]>,
    mut request: Request,
    next: Next,
) -> Response {
    // A `HEAD` is answered by the handler of the `GET` of its route, and
    // checked as that one.
    let method = match request.method().as_str() {
        "HEAD" => "GET".to_owned(),
        other => other.to_owned(),
    };
    let template = request
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();
    let Some(row) = table
        .iter()
        .find(|r| r.route.method.as_str() == method && r.route.path == template)
    else {
        tracing::error!("access.unchecked: {method} {template} has no row in the route table");
        return unchecked("This route has no row in the route table, so it is refused.")
            .into_response();
    };
    let mark = RowMark::new(row);
    request.extensions_mut().insert(mark.clone());
    let answer = next.run(request).await;
    // Fail closed: a route that needs something and answered with success
    // without any check of its row made is a fault of the Hub, and what it
    // answered is withheld.
    let needs_a_check = !matches!(row.need, Need::Open | Need::DashboardOnly);
    if needs_a_check
        && !answer.status().is_client_error()
        && !answer.status().is_server_error()
        && !mark.is_checked()
    {
        tracing::error!(
            "access.unchecked: {method} {template} answered without the check of its row"
        );
        return unchecked(
            "The Hub answered this route without checking its caller, so the answer was withheld.",
        )
        .into_response();
    }
    answer
}

/// The scopes a token of the `dashboard` form has at a route: what its row
/// says it may do. A refused request is refused before its handler runs.
/// What is allowed runs with these scopes alone: the token's own never
/// include more.
pub(in crate::api) fn dashboard_scopes(
    p: &Principal,
    row: &Row,
    now: Millis,
) -> ApiResult<Vec<ScopeEntry>> {
    let mut scopes = vec![TokenScope::Read];
    match row.dashboard {
        Dash::Open => {}
        Dash::Read if READ_AS_ADMIN.contains(&row.route) => {
            // A read that shows an administrator more (the node of a pod):
            // the admin scope only with a fresh sign-in; nothing is refused.
            if access::beyond_limited(&p.subject()) && p.has_fresh_dashboard_sign_in(now) {
                scopes.push(TokenScope::Admin);
            }
        }
        Dash::Read if matches!(row.need, Need::Server(perm) if needs_a_fresh_sign_in(p, perm)) => {
            // A read of the server that only a power beyond the account's
            // own gives: only for a session that signed in by proof a short
            // while ago (C7). Anyone else is answered as their role says,
            // which for these routes is a refusal.
            if !p.has_fresh_dashboard_sign_in(now) {
                return Err(Error::new(
                    ErrorCode::AuthFreshSigninRequired,
                    "An administrator's reads need a sign-in within the last 15 minutes, \
                     with the password or the provider asked again. Sign in again, and \
                     the dashboard goes on.",
                )
                .into());
            }
            scopes.push(TokenScope::Admin);
        }
        Dash::Read => {}
        Dash::Act => {
            let starts = row.need == Need::Space(Perm::SpaceRunsStart)
                || row
                    .cases
                    .iter()
                    .any(|c| c.need == Need::Space(Perm::SpaceRunsStart));
            scopes.push(if starts {
                TokenScope::RUN
            } else {
                TokenScope::DEPLOY
            });
        }
        Dash::Review => return Err(openseat_auth::dashboard::review_required().into()),
    }
    Ok(scopes.into_iter().map(ScopeEntry::from).collect())
}

/// Whether the account holds the server permission through more than its
/// limited power: then the dashboard's token uses it only within fifteen
/// minutes of a sign-in by proof. For the seeded roles that is every server
/// permission of an administrator and no other.
fn needs_a_fresh_sign_in(p: &Principal, perm: Perm) -> bool {
    let subject = p.subject();
    access::server_permissions(&subject).contains(perm)
        && !access::server_permissions(&access::limited(&subject)).contains(perm)
}

fn facts_of(p: &Principal, held: PermSet, is_owner: bool) -> Facts {
    Facts {
        held,
        server: access::server_permissions(&p.subject()),
        grant: p.grant(),
        is_owner,
    }
}

fn fresh_sign_in_needed() -> ApiError {
    Error::new(
        ErrorCode::AuthFreshSigninRequired,
        "An administrator reaches a space that is not their own, or shared with them, \
         only after a sign-in within the last 15 minutes, with the password or the \
         provider asked again. Sign in again, and the dashboard goes on.",
    )
    .into()
}

/// The subject as the space checks see it: the dashboard's token of an
/// administrator with no fresh sign-in has no more than the access the
/// administrator's own account has (DB-25 (3)).
pub(crate) fn effective_subject(app: &App, p: &Principal) -> access::Subject {
    let subject = p.subject();
    if p.is_dashboard()
        && access::beyond_limited(&subject)
        && !p.has_fresh_dashboard_sign_in(app.now())
    {
        access::limited(&subject)
    } else {
        subject
    }
}

/// Whether a request that passed this need may change the space.
fn changes(need: Need) -> bool {
    match need {
        Need::Space(p) | Need::Server(p) => p.class() == Class::Change,
        // The owner's own acts.
        Need::OwnerPerson { .. } | Need::OwnerOrServer { .. } => true,
        Need::Open | Need::Account(_) | Need::DashboardOnly => false,
    }
}

/// The checks of a space, in the order of the checks they replace: a space
/// the caller may not open does not exist for them, then the fresh sign-in
/// of DB-25 (3), then the need (`full`) or its first step. Last, a change of
/// a space that no account owns is refused: a node of a newer release makes
/// it (galaxies, DL-4).
async fn check_space(
    app: &App,
    p: &Principal,
    space: Space,
    need: Need,
    full: bool,
    what: &str,
) -> ApiResult<Granted> {
    let stored = app.store.list_access_rules(space.id).await?;
    let subject = p.subject();
    let access_of = SpaceAccess::of(&space, &stored);
    let held = access::space_permissions(&subject, &access_of);
    let name = space.name.to_string();
    if !held.contains(Perm::SpaceOpen) {
        return Err(Refusal::NotFound.error(&name, what));
    }
    // What an administrator reaches in a space by the role alone, and by no
    // access of their own, needs the fresh sign-in of C7 when the token is
    // the dashboard's: reads and changes alike (DB-25 (3)).
    if p.is_dashboard()
        && access::beyond_limited(&subject)
        && !p.has_fresh_dashboard_sign_in(app.now())
    {
        let plain = access::space_permissions(&access::limited(&subject), &access_of);
        let wanted = match need {
            Need::Space(perm) => perm,
            _ => Perm::SpaceOpen,
        };
        // Asked only when the role gives what the request needs and the
        // account's own access does not; otherwise the check below
        // answers as it would for anybody.
        if held.contains(wanted) && !plain.contains(wanted) {
            return Err(fresh_sign_in_needed());
        }
    }
    let facts = facts_of(p, held, space.owner.is_user(subject.user_id));
    let at = Where::Space(&space.name);
    let decided = if full {
        decide(need, &facts, at)
    } else {
        first_step(need, &facts, at)
    };
    decided.map_err(|r| r.error(&name, what))?;
    if space.owner.user().is_none() && changes(need) {
        return Err(changed_elsewhere(&space).into());
    }
    Ok(Granted {
        space,
        rules: stored,
    })
}

/// The space known by its id, if the credential holds `perm` in it. It is
/// the check of `Caller::space_of` for a `Space` need, for a stream that
/// checks again.
pub async fn space_holding(
    app: &App,
    p: &Principal,
    id: SpaceId,
    perm: Perm,
    what: &str,
) -> ApiResult<Granted> {
    let Some(space) = app.store.space(id).await? else {
        return Err(not_found(what));
    };
    check_space(app, p, space, Need::Space(perm), true, what)
        .await
        .map_err(|e| match e.0.code {
            ErrorCode::RequestNotFound => not_found(what),
            _ => e,
        })
}

/// The check of an account's permission for a caller outside a request,
/// such as the list of spaces a page makes.
pub fn principal_holds(p: &Principal, perm: Perm) -> ApiResult<()> {
    decide(
        Need::Account(perm),
        &facts_of(p, PermSet::EMPTY, false),
        Where::Server,
    )
    .map_err(|r| r.error("", ""))
}

impl Caller {
    /// The check of a row that needs no space, made before the handler
    /// runs: an account's or a server's permission. The creation of a space
    /// is checked here as far as the server role goes, and by
    /// [`Caller::creates`] as far as the scope goes, for it knows the name.
    pub(in crate::api) fn check_head(&self) -> ApiResult<()> {
        let row = self.row;
        match row.need {
            Need::Account(_) => {
                decide(row.need, &self.facts(PermSet::EMPTY, false), Where::Server)
                    .map_err(|r| r.error("", ""))?;
                self.mark.mark();
            }
            Need::Server(Perm::ServerSpacesCreate) => {
                let mut facts = self.facts(PermSet::EMPTY, false);
                facts.grant = ScopeGrant::all();
                decide(row.need, &facts, Where::Server).map_err(|r| r.error("", ""))?;
            }
            Need::Server(_) => {
                decide(row.need, &self.facts(PermSet::EMPTY, false), Where::Server)
                    .map_err(|r| r.error("", ""))?;
                self.mark.mark();
            }
            _ => {}
        }
        Ok(())
    }

    fn facts(&self, held: PermSet, is_owner: bool) -> Facts {
        facts_of(&self.p, held, is_owner)
    }

    fn facts_in(&self, granted: &Granted) -> Facts {
        let subject = self.p.subject();
        let held =
            access::space_permissions(&subject, &SpaceAccess::of(&granted.space, &granted.rules));
        self.facts(held, granted.space.owner.is_user(subject.user_id))
    }

    /// The row of the request.
    pub fn row(&self) -> &'static Row {
        self.row
    }

    /// The space with this name, if the caller's credential meets the
    /// row's need in it. For an `OwnerPerson` row this is the first step:
    /// the handler goes on with [`Caller::owner_person`] or
    /// [`Caller::case`].
    pub async fn space(&self, app: &App, name: &str) -> ApiResult<Granted> {
        let need = self.row.need;
        self.space_in(app, name, need, "space with this name", true)
            .await
    }

    /// The same for a space known by its id, as a deployment or change
    /// names it.
    pub async fn space_of(&self, app: &App, id: SpaceId, what: &str) -> ApiResult<Granted> {
        let need = self.row.need;
        self.space_of_in(app, id, need, what, true).await
    }

    /// The space with this name, if the case of the row is met. The case
    /// takes the place of the row's need.
    pub async fn space_case(
        &self,
        app: &App,
        name: &str,
        case: &'static str,
    ) -> ApiResult<Granted> {
        let need = self.case_need(case)?;
        self.space_in(app, name, need, "space with this name", false)
            .await
    }

    /// The same for a space known by its id.
    pub async fn space_of_case(
        &self,
        app: &App,
        id: SpaceId,
        what: &str,
        case: &'static str,
    ) -> ApiResult<Granted> {
        let need = self.case_need(case)?;
        self.space_of_in(app, id, need, what, false).await
    }

    /// The space of a row that only the dashboard's token reaches, if the
    /// caller holds `perm` in it. `perm` is one of the row's `also`.
    pub async fn space_with(&self, app: &App, name: &str, perm: Perm) -> ApiResult<Granted> {
        if self.row.need != Need::DashboardOnly || !self.row.also.contains(&perm) {
            return Err(self.not_named(perm));
        }
        let granted = self
            .space_in(app, name, Need::Space(perm), "space with this name", false)
            .await?;
        Ok(granted)
    }

    fn case_need(&self, case: &str) -> ApiResult<Need> {
        self.row.case(case).ok_or_else(|| {
            tracing::error!(
                "access.unchecked: {} {} has no case `{case}`",
                self.row.route.method,
                self.row.route.path
            );
            unchecked("This route was asked for a case its row does not have.")
        })
    }

    async fn space_in(
        &self,
        app: &App,
        name: &str,
        need: Need,
        what: &str,
        first: bool,
    ) -> ApiResult<Granted> {
        self.marks_what(need, first)?;
        let Ok(parsed) = name.parse::<SpaceName>() else {
            return Err(not_found(what));
        };
        let Some(space) = app.store.space_by_name(parsed.as_str()).await? else {
            return Err(not_found(what));
        };
        let granted = check_space(app, &self.p, space, need, !first, what).await?;
        self.after_space(need, first);
        Ok(granted)
    }

    async fn space_of_in(
        &self,
        app: &App,
        id: SpaceId,
        need: Need,
        what: &str,
        first: bool,
    ) -> ApiResult<Granted> {
        self.marks_what(need, first)?;
        let Some(space) = app.store.space(id).await? else {
            return Err(not_found(what));
        };
        let granted = check_space(app, &self.p, space, need, !first, what)
            .await
            .map_err(|e| match e.0.code {
                ErrorCode::RequestNotFound => not_found(what),
                _ => e,
            })?;
        self.after_space(need, first);
        Ok(granted)
    }

    /// A handler that finds a space for a row that has no space to find is
    /// a fault of the Hub.
    fn marks_what(&self, need: Need, first: bool) -> ApiResult<()> {
        let fits = match need {
            Need::Space(_) | Need::OwnerPerson { .. } => true,
            Need::Server(_) | Need::OwnerOrServer { .. } => !first,
            Need::Open | Need::Account(_) | Need::DashboardOnly => false,
        };
        if fits {
            Ok(())
        } else {
            tracing::error!(
                "access.unchecked: {} {} asked for a space, which its need does not give",
                self.row.route.method,
                self.row.route.path
            );
            Err(unchecked(
                "This route was asked for a space its row does not give.",
            ))
        }
    }

    /// A check of a space marks the row, but its first step for an
    /// `OwnerPerson` row and for a row whose cases take the place of its need:
    /// the handler completes those with the owner's act or the case.
    fn after_space(&self, need: Need, first: bool) {
        let completed_by_the_handler = matches!(need, Need::OwnerPerson { .. })
            || self
                .row
                .cases
                .iter()
                .any(|c| !matches!(c.need, Need::OwnerPerson { .. }));
        if !(first && completed_by_the_handler) {
            self.mark.mark();
        }
    }

    /// The owner's own act: the caller is the owner of the space, as a
    /// person, and the credential's scope gives the row's permission there
    /// (AC-46). `what` finishes "Only the owner of space `x` can ...".
    pub fn owner_person(&self, granted: &Granted, what: &str) -> ApiResult<()> {
        let Need::OwnerPerson { .. } = self.row.need else {
            return Err(self.not_named(Perm::SpaceDeploy));
        };
        let need = self.row.need;
        self.decide_in(need, Some(granted), what)?;
        self.mark.mark();
        Ok(())
    }

    /// The check of a case of the row, once the handler knows which case
    /// applies: in the space, or on the server with `None`.
    pub fn case(&self, granted: Option<&Granted>, case: &'static str, what: &str) -> ApiResult<()> {
        let need = self.case_need(case)?;
        self.decide_in(need, granted, what)?;
        self.mark.mark();
        Ok(())
    }

    fn decide_in(&self, need: Need, granted: Option<&Granted>, what: &str) -> ApiResult<()> {
        match granted {
            Some(g) => {
                let name = g.space.name.to_string();
                decide(need, &self.facts_in(g), Where::Space(&g.space.name))
                    .map_err(|r| r.error(&name, what))
            }
            None => decide(need, &self.facts(PermSet::EMPTY, false), Where::Server)
                .map_err(|r| r.error("", what)),
        }
    }

    /// The check of creating a space under this name: the server role, and
    /// the credential's scope for that name.
    pub fn creates(&self, name: &SpaceName) -> ApiResult<()> {
        decide(
            Need::Server(Perm::ServerSpacesCreate),
            &self.facts(PermSet::EMPTY, false),
            Where::Create(name),
        )
        .map_err(|r| r.error(name.as_str(), ""))?;
        self.mark.mark();
        Ok(())
    }

    /// Whether the credential holds a server permission that the row names
    /// in `also`, to decide what the handler shows.
    pub fn holds(&self, perm: Perm) -> bool {
        if !self.row.also.contains(&perm) {
            drop(self.not_named(perm));
            return false;
        }
        (access::server_permissions(&self.p.subject()) & self.p.grant().covers(None)).contains(perm)
    }

    /// Whether the caller holds a space permission that the row names in
    /// `also`, in this space, with a credential whose scope covers it, to
    /// decide what the handler shows. The dashboard's token of an
    /// administrator with no fresh sign-in holds what the administrator's
    /// own account holds (DB-25 (3)).
    pub fn holds_in(&self, app: &App, granted: &Granted, perm: Perm) -> bool {
        if !self.row.also.contains(&perm) {
            drop(self.not_named(perm));
            return false;
        }
        (access::space_permissions(
            &effective_subject(app, &self.p),
            &SpaceAccess::of(&granted.space, &granted.rules),
        ) & self.p.grant().covers(Some(&granted.space.name)))
        .contains(perm)
    }

    fn not_named(&self, perm: Perm) -> ApiError {
        tracing::error!(
            "access.unchecked: {} {} asked for {perm}, which its row does not name",
            self.row.route.method,
            self.row.route.path
        );
        unchecked("This route was asked for a permission its row does not name.")
    }
}

/// A caller made for what the Hub does for a person after they agreed to
/// it: the checks of the route, as its row says.
pub(crate) fn of_person(p: Principal, ctx: Ctx, route: &Route) -> ApiResult<Caller> {
    let row = row_for(route);
    let caller = Caller {
        p,
        ctx,
        token: String::new(),
        inner: false,
        row,
        mark: RowMark::new(row),
    };
    caller.check_head()?;
    Ok(caller)
}

#[cfg(test)]
mod tests {
    use super::super::old_dashboard;
    use super::super::table;
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::routing::get;
    use openseat_auth::DashboardSession;
    use openseat_store::model::ServerRole;
    use tower::ServiceExt;

    fn principal(role: ServerRole, signed_in_ago: Option<i64>, now: i64) -> Principal {
        let mut user = openseat_store::conformance::user("someone");
        user.role = role;
        Principal {
            user,
            role,
            groups: Vec::new(),
            galaxies: std::sync::Arc::default(),
            scopes: None,
            session: None,
            token: None,
            signed_in_at: None,
            session_signed_in_at: None,
            session_started_at: None,
            dashboard: Some(DashboardSession {
                session: openseat_types::id::SessionId::new(),
                signed_in_at: signed_in_ago.map(|ago| now - ago),
                replaced_at: None,
            }),
            source_addr: None,
            roles: openseat_auth::permissions::RoleSnapshot::seeded(),
        }
    }

    #[test]
    fn the_dashboards_scopes_are_todays_for_every_row() {
        let now = 10_000_000_000;
        let minute = 60_000;
        let people = [
            principal(ServerRole::Admin, Some(minute), now),
            principal(ServerRole::Admin, Some(20 * minute), now),
            principal(ServerRole::Publisher, Some(minute), now),
        ];
        // A route made since the old table has no rule in it; its column
        // is checked by the table's own test.
        for row in table()
            .iter()
            .filter(|r| !crate::api::oracle::ADDED.contains(&r.route))
        {
            for p in &people {
                let mut old = p.clone();
                let was =
                    old_dashboard::apply_rule(&mut old, old_dashboard::rule_of(&row.route), now);
                let is = dashboard_scopes(p, row, now);
                match (was, is) {
                    (Ok(()), Ok(scopes)) => assert_eq!(
                        old.scopes.as_deref(),
                        Some(scopes.as_slice()),
                        "{} for {:?}",
                        row.name,
                        p.role
                    ),
                    (Err(was), Err(is)) => {
                        assert_eq!(was.0.code, is.0.code, "{} for {:?}", row.name, p.role);
                    }
                    (was, is) => panic!(
                        "{} for {:?}: was {:?}, is {:?}",
                        row.name,
                        p.role,
                        was.is_ok(),
                        is.is_ok()
                    ),
                }
            }
        }
    }

    #[test]
    fn a_server_row_tells_a_missing_permission_from_a_scope_that_does_not_cover_it() {
        let facts = |server: PermSet, grant: ScopeGrant| Facts {
            held: PermSet::EMPTY,
            server,
            grant,
            is_owner: false,
        };
        let need = Need::Server(Perm::ServerStatusRead);
        // Holds it, and the token's scope does not cover it: the scope is
        // what is refused, and the answer says how to get a token that has it.
        let refusal = decide(
            need,
            &facts(
                PermSet::of(&[Perm::ServerStatusRead]),
                ScopeGrant::of_scopes(Some(&[])),
            ),
            Where::Server,
        )
        .unwrap_err();
        assert_eq!(refusal, Refusal::AdminScope(Perm::ServerStatusRead));
        let message = refusal.error("", "").0.message;
        assert!(message.contains("`server.status.read`"), "{message}");
        assert!(message.contains("openseat login --admin"), "{message}");
        // Does not hold it: the account is what is refused.
        let refusal = decide(
            need,
            &facts(PermSet::EMPTY, ScopeGrant::all()),
            Where::Server,
        )
        .unwrap_err();
        assert_eq!(refusal, Refusal::Administrator(Perm::ServerStatusRead));
        assert!(
            refusal
                .error("", "")
                .0
                .message
                .contains("Ask an administrator")
        );
    }

    #[test]
    fn the_refusals_say_what_the_old_checks_said() {
        let mut p = principal(ServerRole::Publisher, None, 0);
        p.scopes = Some(Vec::new());
        // The three texts of AC5 name the permission.
        assert_eq!(
            Refusal::Scope(Perm::SpaceDeploy).error("", "").0.message,
            "Your token's scope does not cover `space.deploy`. Make a token that has it."
        );
        assert_eq!(
            Refusal::Administrator(Perm::ServerUsersManage)
                .error("", "")
                .0
                .message,
            "You need the permission `server.users.manage` to do this. Ask an administrator."
        );
        assert_eq!(
            Refusal::Publisher.error("", "").0.message,
            "You need the permission `server.spaces.create` to do this. Ask an administrator."
        );
        let old = p.require_token_management().unwrap_err();
        assert_eq!(Refusal::Tokens.error("", "").0.message, old.message);
        for refusal in [
            Refusal::Scope(Perm::SpaceDeploy),
            Refusal::Administrator(Perm::ServerUsersManage),
            Refusal::AdminScope(Perm::ServerUsersManage),
            Refusal::Publisher,
            Refusal::Tokens,
            Refusal::OwnerOnly,
            Refusal::NotHeld {
                owner: true,
                perm: Perm::SpaceDeploy,
            },
        ] {
            assert_eq!(refusal.error("x", "y").0.code, ErrorCode::AuthForbidden);
        }
        assert_eq!(
            Refusal::NotFound.error("x", "space with this name").0.code,
            ErrorCode::RequestNotFound
        );
        assert_eq!(
            Refusal::NotHeld {
                owner: false,
                perm: Perm::SpaceDeploy
            }
            .error("sales", "")
            .0
            .message,
            "You need the permission `space.deploy` in space `sales` to do this. Ask an owner of \
             the space."
        );
        assert_eq!(
            Refusal::OwnerOnly
                .error("sales", "approve its state")
                .0
                .message,
            "Only the owner of space `sales` can approve its state."
        );
    }

    async fn answer(router: &Router, path: &str) -> (StatusCode, Option<String>) {
        let request = HttpRequest::builder()
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let code = response
            .extensions()
            .get::<crate::api::ErrorMark>()
            .map(|m| m.0.code.as_str().to_owned());
        (status, code)
    }

    #[test]
    fn a_mark_remembers_that_its_row_was_checked() {
        let mark = RowMark::new(super::super::row_for(&openseat_types::api::spaces::LIST));
        assert!(!mark.is_checked());
        let kept = mark.clone();
        mark.mark();
        assert!(kept.is_checked(), "a copy of the mark shares it");
    }

    #[tokio::test]
    async fn a_route_without_a_row_answers_500_access_unchecked() {
        let ran = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&ran);
        let router = Router::new()
            .route(
                "/t/{name}",
                get(move || async move {
                    seen.store(true, Ordering::SeqCst);
                    "ran"
                }),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                &[] as &'static [Row],
                layer,
            ));
        let (status, code) = answer(&router, "/t/x").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code.as_deref(), Some("access.unchecked"));
        assert!(!ran.load(Ordering::SeqCst), "the handler ran");
    }

    /// A router with the real table whose one route answers without any
    /// check, or with the mark of one.
    fn space_router(marks: bool) -> Router {
        let handler = move |axum::Extension(mark): axum::Extension<RowMark>| async move {
            if marks {
                mark.mark();
            }
            "answered"
        };
        Router::new()
            .route("/api/v1/spaces/{name}", get(handler))
            .route_layer(axum::middleware::from_fn_with_state(table(), layer))
    }

    #[tokio::test]
    async fn a_handler_of_a_space_row_that_skips_its_check_answers_500() {
        let (status, code) = answer(&space_router(false), "/api/v1/spaces/x").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code.as_deref(), Some("access.unchecked"));
        // The same handler, once it has made the check of its row.
        let (status, _) = answer(&space_router(true), "/api/v1/spaces/x").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unmarked_refusal_stays_what_it_is_and_an_open_row_is_not_replaced() {
        // A handler that refused before its check: its 400 is its answer.
        let router = Router::new()
            .route(
                "/api/v1/spaces/{name}",
                get(|| async { (StatusCode::BAD_REQUEST, "no") }),
            )
            .route_layer(axum::middleware::from_fn_with_state(table(), layer));
        let (status, code) = answer(&router, "/api/v1/spaces/x").await;
        assert_eq!((status, code), (StatusCode::BAD_REQUEST, None));
        // A route that needs nothing answers without a mark.
        let router = Router::new()
            .route("/api/v1/meta", get(|| async { "open" }))
            .route_layer(axum::middleware::from_fn_with_state(table(), layer));
        let (status, _) = answer(&router, "/api/v1/meta").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_head_request_is_checked_as_the_get_of_its_route() {
        let head = |router: Router, path: &'static str| async move {
            let request = HttpRequest::builder()
                .method("HEAD")
                .uri(path)
                .body(Body::empty())
                .unwrap();
            router.oneshot(request).await.unwrap().status()
        };
        let open = Router::new()
            .route("/api/v1/meta", get(|| async { "open" }))
            .route_layer(axum::middleware::from_fn_with_state(table(), layer));
        assert_eq!(head(open, "/api/v1/meta").await, StatusCode::OK);
        // On a route that needs a check, a HEAD that skips it is withheld
        // as a GET is.
        assert_eq!(
            head(space_router(false), "/api/v1/spaces/x").await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            head(space_router(true), "/api/v1/spaces/x").await,
            StatusCode::OK
        );
    }

    #[test]
    fn a_caller_made_for_a_review_is_checked_as_its_route_is() {
        use openseat_types::api::{integrations, tokens};
        let session = |role| {
            let mut p = principal(role, None, 0);
            p.scopes = None;
            p.dashboard = None;
            p
        };
        let ctx = || Ctx {
            request_id: String::new(),
            client: [127, 0, 0, 1].into(),
            https: false,
        };
        let refused = of_person(session(ServerRole::Publisher), ctx(), &integrations::CREATE);
        let Err(error) = refused else {
            panic!("a publisher was let make an integration")
        };
        assert_eq!(error.0.code, ErrorCode::AuthForbidden);
        assert!(of_person(session(ServerRole::Admin), ctx(), &integrations::CREATE).is_ok());
        let refused = of_person(
            session(ServerRole::Publisher),
            ctx(),
            &integrations::DISCOVER,
        );
        let Err(error) = refused else {
            panic!("a publisher was let read a service's metadata")
        };
        assert_eq!(error.0.code, ErrorCode::AuthForbidden);
        assert!(of_person(session(ServerRole::Admin), ctx(), &integrations::DISCOVER).is_ok());
        assert!(of_person(session(ServerRole::Publisher), ctx(), &tokens::LIST).is_ok());
    }
}
