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
use openseat_auth::galaxies::{galaxy_not_found, no_offer};
use openseat_store::model::{AccessRule, Galaxy, Millis, Owner, Space, SpaceOffer};
use openseat_store::repo::{AccessRepo, GalaxyRepo, SpaceRepo};
use openseat_types::api::Route;
use openseat_types::api::tokens::{ScopeEntry, TokenScope};
use openseat_types::config::GalaxiesConfig;
use openseat_types::galaxies::{GalaxyName, turned_off};
use openseat_types::id::{GalaxyId, SpaceId, SpaceName};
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
    /// Whether a galaxy owns the space, so that no account does.
    pub galaxy_owned: bool,
    /// The permissions held in the galaxy, or none with no galaxy.
    pub galaxy: PermSet,
    /// Whether an offer of the space names the caller, by an account that
    /// may still make it (GX-18).
    pub offered: bool,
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
    /// A galaxy that exists.
    Galaxy(&'a GalaxyName),
    /// A galaxy and a space: the space is in it, or is to be moved in.
    GalaxySpace(&'a GalaxyName, &'a SpaceName),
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
    /// An act of the owner in person on a galaxy's space.
    GalaxyOwned,
    /// There is no such galaxy, or the caller may not open it: one answer.
    GalaxyNotFound,
    NotHeldInGalaxy(Perm),
    /// The space is not in the galaxy, or the caller may not open it: one
    /// answer.
    NotInGalaxy,
    /// No live offer of the space names the caller.
    NoOffer,
}

impl Refusal {
    /// The error of the refusal. The texts are those of the checks that the
    /// route table replaced. `place` is the name of the space, or of the
    /// galaxy where the refusal is about one.
    pub fn error(self, place: &str, what: &str) -> ApiError {
        match self {
            Refusal::NotFound => not_found(what),
            // The permission is named: a role an administrator made has no
            // name that tells what it allows (design, section 8).
            Refusal::NotHeld { perm, .. } => forbidden(format!(
                "You need the permission `{}` in space `{place}` to do this. Ask an owner of \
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
                forbidden(format!("Only the owner of space `{place}` can {what}."))
            }
            Refusal::GalaxyOwned => Error::new(
                ErrorCode::SpaceGalaxyOwned,
                format!(
                    "You cannot {what}: space `{place}` belongs to a galaxy, and only an account \
                     that owns a space does that."
                ),
            )
            .into(),
            Refusal::GalaxyNotFound => galaxy_not_found().into(),
            Refusal::NotHeldInGalaxy(perm) => forbidden(format!(
                "You need the permission `{}` in the galaxy `{place}` to do this. Ask an owner of \
                 the galaxy.",
                perm.name()
            )),
            Refusal::NotInGalaxy => Error::new(
                ErrorCode::GalaxySpaceNotIn,
                "There is no such space here, or you may not open it.",
            )
            .into(),
            Refusal::NoOffer => no_offer().into(),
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
        Where::Galaxy(_) | Where::GalaxySpace(..) if !facts.galaxy.contains(Perm::GalaxyOpen) => {
            Err(Refusal::GalaxyNotFound)
        }
        Where::GalaxySpace(..) if !facts.held.contains(Perm::SpaceOpen) => {
            Err(Refusal::NotInGalaxy)
        }
        _ => Ok(()),
    }
}

/// A permission in a galaxy: held there, then covered by the credential,
/// whose scope is the same for every galaxy (GX-55).
fn in_galaxy(facts: &Facts, perm: Perm) -> Result<(), Refusal> {
    if !facts.galaxy.contains(perm) {
        Err(Refusal::NotHeldInGalaxy(perm))
    } else if !facts.grant.covers_galaxies().contains(perm) {
        Err(Refusal::Scope(perm))
    } else {
        Ok(())
    }
}

/// A permission in a space: held there, then covered by the credential.
fn in_space(facts: &Facts, name: &SpaceName, perm: Perm) -> Result<(), Refusal> {
    if !facts.held.contains(perm) {
        Err(Refusal::NotHeld {
            owner: owner_only(perm),
            perm,
        })
    } else if !facts.grant.covers(Some(name)).contains(perm) {
        Err(Refusal::Scope(perm))
    } else {
        Ok(())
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
        Where::Space(n) | Where::Create(n) | Where::GalaxySpace(_, n) => Some(n),
        Where::Server | Where::Galaxy(_) => None,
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
            in_space(facts, name, p)
        }
        Need::OwnerPerson { scope } => {
            let Where::Space(_) = at else {
                return Err(Refusal::NotFound);
            };
            opens(facts, at)?;
            // Only once the case is known: a service integration is attached
            // to a galaxy's space too.
            if identity && facts.galaxy_owned {
                return Err(Refusal::GalaxyOwned);
            }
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
            } else if facts.galaxy_owned {
                Err(if facts.server.contains(server) {
                    Refusal::AdminScope(server)
                } else {
                    Refusal::Administrator(server)
                })
            } else {
                Err(Refusal::OwnerOnly)
            }
        }
        Need::Galaxy(p) => {
            let Where::Galaxy(_) = at else {
                return Err(Refusal::GalaxyNotFound);
            };
            opens(facts, at)?;
            in_galaxy(facts, p)
        }
        Need::GalaxySpace(p, q) => {
            let Where::GalaxySpace(_, name) = at else {
                return Err(Refusal::NotInGalaxy);
            };
            opens(facts, at)?;
            in_galaxy(facts, p)?;
            in_space(facts, name, q)
        }
        // Whom the offer names need not open the space: accepting it is what
        // gives the space to them.
        Need::Offered => {
            let Where::Space(name) = at else {
                return Err(Refusal::NoOffer);
            };
            if !facts.offered {
                return Err(Refusal::NoOffer);
            }
            let creates = Perm::ServerSpacesCreate;
            if !facts.server.contains(creates) {
                return Err(Refusal::Publisher);
            }
            if !facts.grant.covers(Some(name)).contains(creates) {
                return Err(Refusal::Scope(creates));
            }
            Ok(())
        }
    }
}

/// A space the caller may act on, with its rules.
pub struct Granted {
    pub space: Space,
    pub rules: Vec<AccessRule>,
}

impl Granted {
    /// Refuses an act of the owner in person on a galaxy's space, before
    /// anything else of the act is looked at. `what` finishes "You cannot".
    pub fn owned_by_an_account(&self, what: &str) -> ApiResult<()> {
        if matches!(self.space.owner, Owner::Galaxy(_)) {
            return Err(Refusal::GalaxyOwned.error(self.space.name.as_str(), what));
        }
        Ok(())
    }
}

/// A galaxy the caller may act on, with the permissions the account holds in
/// it now: the credential's scope does not narrow them.
pub struct GrantedGalaxy {
    pub galaxy: Galaxy,
    pub held: PermSet,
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

/// Refuses a row of galaxies while `galaxies.enabled` is off (GX-78). It is
/// asked where a `Caller` is made, and nowhere else: the caller is known, and
/// nothing about a galaxy was looked up.
pub(crate) fn refuse_turned_off(galaxies: &GalaxiesConfig, row: &Row) -> ApiResult<()> {
    if row.of_galaxies() && !galaxies.enabled {
        return Err(turned_off().into());
    }
    Ok(())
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
        // A list for who may make a change in the galaxy: the word `read` has
        // no permission that changes. The person's own role is asked still.
        Dash::Read if matches!(row.need, Need::Galaxy(perm) if perm.class() == Class::Change) => {
            scopes.push(TokenScope::DEPLOY);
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
        galaxy_owned: false,
        galaxy: PermSet::EMPTY,
        offered: false,
    }
}

/// `reached` names what is reached by the role alone: "a space that is not
/// their own, or shared with them".
fn fresh_sign_in_needed(reached: &str) -> ApiError {
    Error::new(
        ErrorCode::AuthFreshSigninRequired,
        format!(
            "An administrator reaches {reached}, only after a sign-in within the last 15 \
             minutes, with the password or the provider asked again. Sign in again, and the \
             dashboard goes on."
        ),
    )
    .into()
}

/// The galaxy permissions of the caller, for a need of `perm` there: those of
/// the subject as the dashboard's token has it with no fresh sign-in
/// (DB-25 (3)). Where a fresh sign-in would give what is asked, and only
/// there, the answer is to sign in.
fn galaxy_held(app: &App, p: &Principal, id: GalaxyId, perm: Perm) -> ApiResult<PermSet> {
    let held = access::galaxy_permissions(&effective_subject(app, p), id);
    let wanted = if held.contains(Perm::GalaxyOpen) {
        perm
    } else {
        Perm::GalaxyOpen
    };
    if !held.contains(wanted) && access::galaxy_permissions(&p.subject(), id).contains(wanted) {
        return Err(fresh_sign_in_needed(
            "a galaxy, or a part of one, that no role of their own there gives them",
        ));
    }
    Ok(held)
}

/// The subject as the space checks see it: the dashboard's token of an
/// administrator with no fresh sign-in has no more than the access the
/// administrator's own account has (DB-25 (3)).
pub(crate) fn effective_subject(app: &App, p: &Principal) -> access::Subject {
    p.effective_subject(app.now())
}

/// Whether the credential holds `perm` in the space under these rules: the
/// account has it there, and the scope covers it. The dashboard's token of an
/// administrator with no fresh sign-in holds what the administrator's own
/// account holds (DB-25 (3)).
pub(crate) fn holds_here(
    p: &Principal,
    space: &Space,
    rules: &[AccessRule],
    perm: Perm,
    now: i64,
) -> bool {
    let held = access::space_permissions(&p.effective_subject(now), &SpaceAccess::of(space, rules));
    (held & p.grant().covers(Some(&space.name))).contains(perm)
}

/// Whether a request that passed this need may change the space.
fn changes(need: Need) -> bool {
    match need {
        Need::Space(p) | Need::Server(p) | Need::Galaxy(p) => p.class() == Class::Change,
        Need::GalaxySpace(p, q) => [p, q].iter().any(|p| p.class() == Class::Change),
        // The owner's own acts, and taking a space over.
        Need::OwnerPerson { .. } | Need::OwnerOrServer { .. } | Need::Offered => true,
        Need::Open | Need::Account(_) | Need::DashboardOnly => false,
    }
}

/// The checks of a space, in the order of the checks they replace: a space
/// the caller may not open does not exist for them, then the fresh sign-in
/// of DB-25 (3), then the need (`full`) or its first step. Last, a change of
/// a space whose owner is not known is refused: a node of a newer release makes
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
            return Err(fresh_sign_in_needed(
                "a space that is not their own, or shared with them",
            ));
        }
    }
    let mut facts = facts_of(p, held, space.owner.is_user(subject.user_id));
    facts.galaxy_owned = matches!(space.owner, Owner::Galaxy(_));
    let at = Where::Space(&space.name);
    let decided = if full {
        decide(need, &facts, at)
    } else {
        first_step(need, &facts, at)
    };
    decided.map_err(|r| r.error(&name, what))?;
    if !openseat_deploy::owner_runs_here(&space.owner) && changes(need) {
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

/// The galaxy with this name. A text that is no galaxy's name has the answer
/// of a name that no galaxy has.
async fn named_galaxy(app: &App, name: &str) -> ApiResult<Galaxy> {
    let found = match name.parse::<GalaxyName>() {
        Ok(name) => app.store.galaxy_by_name(name.as_str()).await?,
        Err(_) => None,
    };
    found.ok_or_else(|| galaxy_not_found().into())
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
        self.facts_at(&SpaceAccess::of(&granted.space, &granted.rules))
    }

    fn facts_at(&self, space: &SpaceAccess<'_>) -> Facts {
        let subject = self.p.subject();
        let held = access::space_permissions(&subject, space);
        Facts {
            galaxy_owned: matches!(space.owner, Owner::Galaxy(_)),
            ..self.facts(held, space.owner.is_user(subject.user_id))
        }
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
            Need::Open
            | Need::Account(_)
            | Need::DashboardOnly
            | Need::Galaxy(_)
            | Need::GalaxySpace(..)
            | Need::Offered => false,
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
    /// the handler completes those with the owner's act or the case. A case
    /// that is asked beside the need does not hold it back.
    fn after_space(&self, need: Need, first: bool) {
        let completed_by_the_handler =
            matches!(need, Need::OwnerPerson { .. }) || self.row.cases.iter().any(|c| !c.beside);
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

    /// The check of a case of the row in a space that the request is about to
    /// make, with the owner and the rules it will have: refused as the same
    /// need is in a space that is there.
    pub(crate) fn case_in_a_new_space(
        &self,
        name: &SpaceName,
        made: &SpaceAccess<'_>,
        case: &'static str,
    ) -> ApiResult<()> {
        let need = self.case_need(case)?;
        decide(need, &self.facts_at(made), Where::Space(name))
            .map_err(|r| r.error(name.as_str(), ""))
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

    /// The galaxy with this name, if the caller's credential meets the row's
    /// need in it. For whoever may not open it, there is none.
    pub(crate) async fn galaxy(&self, app: &App, name: &str) -> ApiResult<GrantedGalaxy> {
        self.galaxy_with(app, name, self.row.need).await
    }

    /// The same for a case of the row, which is asked in the galaxy too and
    /// holds the row's need.
    pub(crate) async fn galaxy_case(
        &self,
        app: &App,
        name: &str,
        case: &'static str,
    ) -> ApiResult<GrantedGalaxy> {
        let need = self.case_need(case)?;
        self.galaxy_with(app, name, need).await
    }

    async fn galaxy_with(&self, app: &App, name: &str, need: Need) -> ApiResult<GrantedGalaxy> {
        let Need::Galaxy(perm) = need else {
            return Err(self.no_galaxy_here());
        };
        let galaxy = named_galaxy(app, name).await?;
        let held = galaxy_held(app, &self.p, galaxy.id, perm)?;
        let mut facts = self.facts(PermSet::EMPTY, false);
        facts.galaxy = held;
        decide(need, &facts, Where::Galaxy(&galaxy.name))
            .map_err(|r| r.error(galaxy.name.as_str(), ""))?;
        self.mark.mark();
        Ok(GrantedGalaxy { galaxy, held })
    }

    /// The galaxy with this name, for a row whose need is a server
    /// permission, which was asked before the handler ran.
    pub(crate) async fn any_galaxy(&self, app: &App, name: &str) -> ApiResult<GrantedGalaxy> {
        if !matches!(self.row.need, Need::Server(_)) {
            return Err(self.no_galaxy_here());
        }
        let galaxy = named_galaxy(app, name).await?;
        let held = access::galaxy_permissions(&effective_subject(app, &self.p), galaxy.id);
        Ok(GrantedGalaxy { galaxy, held })
    }

    /// The galaxy and its space, if the caller's credential meets the row's
    /// need in both. A space that is not in the galaxy, one that does not
    /// exist and one the caller may not open have the same answer.
    pub(crate) async fn galaxy_space(
        &self,
        app: &App,
        galaxy: &str,
        space: &str,
    ) -> ApiResult<(GrantedGalaxy, Granted)> {
        self.galaxy_and_space(app, galaxy, space, false).await
    }

    /// The same for a space that is to be moved into the galaxy, whoever owns
    /// it now: one that does not exist and one the caller may not open have
    /// the same answer.
    pub(crate) async fn space_to_adopt(
        &self,
        app: &App,
        galaxy: &str,
        space: &str,
    ) -> ApiResult<(GrantedGalaxy, Granted)> {
        self.galaxy_and_space(app, galaxy, space, true).await
    }

    /// The space of the offer to the caller, with the offer. Every other
    /// account is told that there is none, whether the space exists or not.
    pub(crate) async fn offered(&self, app: &App, name: &str) -> ApiResult<(SpaceOffer, Space)> {
        if self.row.need != Need::Offered {
            return Err(self.no_galaxy_here());
        }
        let space = match name.parse::<SpaceName>() {
            Ok(name) => app.store.space_by_name(name.as_str()).await?,
            Err(_) => None,
        };
        let offer = match &space {
            Some(space) => app.auth.offer_to(&self.p, space).await?,
            None => None,
        };
        let Some((offer, space)) = offer.zip(space) else {
            return Err(Refusal::NoOffer.error("", ""));
        };
        let mut facts = self.facts(PermSet::EMPTY, false);
        facts.offered = true;
        decide(self.row.need, &facts, Where::Space(&space.name))
            .map_err(|r| r.error(space.name.as_str(), ""))?;
        self.mark.mark();
        Ok((offer, space))
    }

    async fn galaxy_and_space(
        &self,
        app: &App,
        galaxy: &str,
        space: &str,
        adopts: bool,
    ) -> ApiResult<(GrantedGalaxy, Granted)> {
        let Need::GalaxySpace(perm, there) = self.row.need else {
            return Err(self.no_galaxy_here());
        };
        let galaxy = named_galaxy(app, galaxy).await?;
        let held = galaxy_held(app, &self.p, galaxy.id, perm)?;
        let refuse = |r: Refusal, space: &str| match r {
            Refusal::NotHeldInGalaxy(_) => r.error(galaxy.name.as_str(), ""),
            _ => r.error(space, ""),
        };
        let mut facts = self.facts(PermSet::EMPTY, false);
        facts.galaxy = held;
        // Before the space is looked up: who does not open the galaxy learns
        // nothing about its spaces.
        opens(&facts, Where::Galaxy(&galaxy.name)).map_err(|r| refuse(r, space))?;
        let found = match space.parse::<SpaceName>() {
            Ok(name) => app.store.space_by_name(name.as_str()).await?,
            Err(_) => None,
        };
        let Some(space) = found.filter(|s| adopts || s.owner == Owner::Galaxy(galaxy.id)) else {
            return Err(refuse(Refusal::NotInGalaxy, space));
        };
        let rules = app.store.list_access_rules(space.id).await?;
        let at = SpaceAccess::of(&space, &rules);
        facts.held = access::space_permissions(&effective_subject(app, &self.p), &at);
        let full = access::space_permissions(&self.p.subject(), &at);
        let wanted = if facts.held.contains(Perm::SpaceOpen) {
            there
        } else {
            Perm::SpaceOpen
        };
        if !facts.held.contains(wanted) && full.contains(wanted) {
            return Err(fresh_sign_in_needed(
                "a space that is not their own, or shared with them",
            ));
        }
        decide(
            self.row.need,
            &facts,
            Where::GalaxySpace(&galaxy.name, &space.name),
        )
        .map_err(|r| refuse(r, space.name.as_str()))?;
        self.mark.mark();
        Ok((GrantedGalaxy { galaxy, held }, Granted { space, rules }))
    }

    /// A handler that finds a galaxy for a row that names none is a fault of
    /// the Hub.
    fn no_galaxy_here(&self) -> ApiError {
        tracing::error!(
            "access.unchecked: {} {} asked for a galaxy, which its need does not give",
            self.row.route.method,
            self.row.route.path
        );
        unchecked("This route was asked for a galaxy its row does not give.")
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
        holds_here(&self.p, &granted.space, &granted.rules, perm, app.now())
    }

    /// What the caller holds in the galaxy that owns the space, if that has
    /// `galaxy.open`, which the row names in `also`, with a credential whose
    /// scope covers it, to decide what the handler shows of the galaxy. A
    /// personal space has no galaxy.
    pub(crate) fn opened_galaxy(&self, app: &App, space: &Space) -> Option<(GalaxyId, PermSet)> {
        let open = Perm::GalaxyOpen;
        if !self.row.also.contains(&open) {
            drop(self.not_named(open));
            return None;
        }
        let galaxy = space.owner.galaxy()?;
        let held = access::galaxy_permissions(&effective_subject(app, &self.p), galaxy);
        (held & self.p.grant().covers_galaxies())
            .contains(open)
            .then_some((galaxy, held))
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
pub(crate) fn of_person(
    galaxies: &GalaxiesConfig,
    p: Principal,
    ctx: Ctx,
    route: &Route,
) -> ApiResult<Caller> {
    let row = row_for(route);
    refuse_turned_off(galaxies, row)?;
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
            login_token: false,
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

    /// What a page or an answer names by a permission: the account holds it
    /// in the space, the token's scope covers it there, and what an
    /// administrator holds by the role alone needs the fresh sign-in.
    #[test]
    fn a_permission_is_held_here_by_the_account_and_its_token() {
        use openseat_store::conformance::{space, user};
        let now = 10_000_000_000;
        let read = Perm::SpaceSettingsRead;
        let holds = |p: &Principal, space: &Space| holds_here(p, space, &[], read, now);
        let mut owner = principal(ServerRole::Publisher, None, now);
        let own = space("own", &owner.user);
        let other = space("other", &user("another"));
        assert!(holds(&owner, &own));
        assert!(!holds(&owner, &other));
        for (scopes, covers) in [
            (vec!["space.open"], false),
            (vec!["space.open", "space.settings.read"], true),
            (vec!["read"], true),
        ] {
            let parsed = scopes
                .iter()
                .map(|scope| ScopeEntry::parse_stored(scope).unwrap());
            owner.scopes = Some(parsed.collect());
            assert_eq!(holds(&owner, &own), covers, "{scopes:?}");
        }
        let fresh = principal(ServerRole::Admin, Some(1000), now);
        let stale = principal(ServerRole::Admin, Some(3_600_000), now);
        assert!(holds(&fresh, &other));
        assert!(!holds(&stale, &other));
    }

    #[test]
    fn a_server_row_tells_a_missing_permission_from_a_scope_that_does_not_cover_it() {
        let facts = |server: PermSet, grant: ScopeGrant| Facts {
            held: PermSet::EMPTY,
            server,
            grant,
            is_owner: false,
            galaxy_owned: false,
            galaxy: PermSet::EMPTY,
            offered: false,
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
        let refused = of_person(
            &GalaxiesConfig::default(),
            session(ServerRole::Publisher),
            ctx(),
            &integrations::CREATE,
        );
        let Err(error) = refused else {
            panic!("a publisher was let make an integration")
        };
        assert_eq!(error.0.code, ErrorCode::AuthForbidden);
        assert!(
            of_person(
                &GalaxiesConfig::default(),
                session(ServerRole::Admin),
                ctx(),
                &integrations::CREATE
            )
            .is_ok()
        );
        let refused = of_person(
            &GalaxiesConfig::default(),
            session(ServerRole::Publisher),
            ctx(),
            &integrations::DISCOVER,
        );
        let Err(error) = refused else {
            panic!("a publisher was let read a service's metadata")
        };
        assert_eq!(error.0.code, ErrorCode::AuthForbidden);
        assert!(
            of_person(
                &GalaxiesConfig::default(),
                session(ServerRole::Admin),
                ctx(),
                &integrations::DISCOVER
            )
            .is_ok()
        );
        assert!(
            of_person(
                &GalaxiesConfig::default(),
                session(ServerRole::Publisher),
                ctx(),
                &tokens::LIST
            )
            .is_ok()
        );
    }

    /// Facts that meet every need below, for a test to take from.
    fn galaxy_facts() -> Facts {
        Facts {
            held: PermSet::of(&[Perm::SpaceOpen, Perm::SpaceDelete]),
            server: PermSet::of(&[Perm::ServerSpacesCreate]),
            grant: ScopeGrant::all(),
            is_owner: false,
            galaxy_owned: true,
            galaxy: PermSet::of(&[Perm::GalaxyOpen, Perm::GalaxySpacesTransfer]),
            offered: true,
        }
    }

    #[test]
    fn a_galaxy_is_opened_first_then_the_permission_then_the_scope() {
        let galaxy: GalaxyName = "analytics".parse().unwrap();
        let space: SpaceName = "sales".parse().unwrap();
        let perm = Perm::GalaxySpacesTransfer;
        let need = Need::Galaxy(perm);
        let at = Where::Galaxy(&galaxy);
        assert_eq!(decide(need, &galaxy_facts(), at), Ok(()));
        // Without `galaxy.open` nothing else is told, whatever else is held.
        let mut facts = galaxy_facts();
        facts.galaxy = PermSet::of(&[perm]);
        assert_eq!(decide(need, &facts, at), Err(Refusal::GalaxyNotFound));
        let mut facts = galaxy_facts();
        facts.galaxy = PermSet::of(&[Perm::GalaxyOpen]);
        assert_eq!(
            decide(need, &facts, at),
            Err(Refusal::NotHeldInGalaxy(perm))
        );
        let mut facts = galaxy_facts();
        facts.grant = ScopeGrant::of_scopes(Some(&[TokenScope::Read]));
        assert_eq!(decide(need, &facts, at), Err(Refusal::Scope(perm)));
        // A permission of a galaxy is not one of the server or of a space.
        for elsewhere in [Where::Server, Where::Space(&space)] {
            let decided = decide(need, &galaxy_facts(), elsewhere);
            assert_eq!(decided, Err(Refusal::GalaxyNotFound));
        }
    }

    #[test]
    fn a_space_of_a_galaxy_needs_both() {
        let galaxy: GalaxyName = "analytics".parse().unwrap();
        let space: SpaceName = "sales".parse().unwrap();
        let (there, here) = (Perm::GalaxySpacesTransfer, Perm::SpaceDelete);
        let need = Need::GalaxySpace(there, here);
        let at = Where::GalaxySpace(&galaxy, &space);
        assert_eq!(decide(need, &galaxy_facts(), at), Ok(()));
        let galaxy_of = |galaxy: &[Perm]| Facts {
            galaxy: PermSet::of(galaxy),
            ..galaxy_facts()
        };
        let space_of = |held: &[Perm]| Facts {
            held: PermSet::of(held),
            ..galaxy_facts()
        };
        for (facts, refusal) in [
            (galaxy_of(&[there]), Refusal::GalaxyNotFound),
            // The space the caller may not open is told of before what the
            // galaxy lacks.
            (space_of(&[here]), Refusal::NotInGalaxy),
            (
                galaxy_of(&[Perm::GalaxyOpen]),
                Refusal::NotHeldInGalaxy(there),
            ),
            (
                space_of(&[Perm::SpaceOpen]),
                Refusal::NotHeld {
                    owner: true,
                    perm: here,
                },
            ),
            (
                Facts {
                    grant: ScopeGrant::of_scopes(Some(&[TokenScope::Read])),
                    ..galaxy_facts()
                },
                Refusal::Scope(there),
            ),
        ] {
            assert_eq!(decide(need, &facts, at), Err(refusal));
        }
        let decided = decide(need, &galaxy_facts(), Where::Space(&space));
        assert_eq!(decided, Err(Refusal::NotInGalaxy));
    }

    #[test]
    fn an_offer_is_for_whom_it_names() {
        let space: SpaceName = "sales".parse().unwrap();
        let at = Where::Space(&space);
        let creates = Perm::ServerSpacesCreate;
        // The space need not be open to them yet.
        let mut facts = galaxy_facts();
        facts.held = PermSet::EMPTY;
        assert_eq!(decide(Need::Offered, &facts, at), Ok(()));
        // Without an offer nothing else is told.
        facts.server = PermSet::EMPTY;
        facts.offered = false;
        assert_eq!(decide(Need::Offered, &facts, at), Err(Refusal::NoOffer));
        facts.offered = true;
        assert_eq!(decide(Need::Offered, &facts, at), Err(Refusal::Publisher));
        facts.server = PermSet::of(&[creates]);
        facts.grant = ScopeGrant::of_scopes(Some(&[TokenScope::Read]));
        assert_eq!(
            decide(Need::Offered, &facts, at),
            Err(Refusal::Scope(creates))
        );
        let decided = decide(Need::Offered, &galaxy_facts(), Where::Server);
        assert_eq!(decided, Err(Refusal::NoOffer));
    }

    #[test]
    fn the_refusals_of_a_galaxy_have_their_codes() {
        let perm = Perm::GalaxyDelete;
        for (refusal, code) in [
            (Refusal::GalaxyNotFound, ErrorCode::GalaxyNotFound),
            (Refusal::NotInGalaxy, ErrorCode::GalaxySpaceNotIn),
            (Refusal::NoOffer, ErrorCode::OfferNotFound),
            (Refusal::NotHeldInGalaxy(perm), ErrorCode::AuthForbidden),
        ] {
            assert_eq!(refusal.error("analytics", "").0.code, code);
        }
        let message = Refusal::NotHeldInGalaxy(perm)
            .error("analytics", "")
            .0
            .message;
        assert!(message.contains("`galaxy.delete`"), "{message}");
        assert!(message.contains("`analytics`"), "{message}");
        // What says that there is none does not repeat the name.
        for refusal in [Refusal::GalaxyNotFound, Refusal::NotInGalaxy] {
            let message = refusal.error("analytics", "").0.message;
            assert!(!message.contains("analytics"), "{message}");
        }
    }

    /// What only the account that owns a space does is no act on a galaxy's
    /// space, by whoever; who may not open the space is not told whose it is.
    #[test]
    fn an_act_of_the_owner_in_person_is_none_on_a_galaxys_space() {
        let space: SpaceName = "sales".parse().unwrap();
        let at = Where::Space(&space);
        let person = Need::OwnerPerson {
            scope: Perm::SpaceDeploy,
        };
        let facts = galaxy_facts();
        assert_eq!(decide(person, &facts, at), Err(Refusal::GalaxyOwned));
        assert_eq!(first_step(person, &facts, at), Ok(()));
        let hidden = Facts {
            held: PermSet::EMPTY,
            ..galaxy_facts()
        };
        assert_eq!(decide(person, &hidden, at), Err(Refusal::NotFound));
        // The server permission alone counts for the other need.
        let manage = Perm::ServerIntegrationsManage;
        let either = Need::OwnerOrServer {
            space: Perm::SpaceDeploy,
            server: manage,
        };
        let refused = decide(either, &facts, at);
        assert_eq!(refused, Err(Refusal::Administrator(manage)));
        let mut facts = galaxy_facts();
        facts.server = PermSet::of(&[manage]);
        assert_eq!(decide(either, &facts, at), Ok(()));
        facts.grant = ScopeGrant::of_scopes(Some(&[TokenScope::DEPLOY]));
        let refused = decide(either, &facts, at);
        assert_eq!(refused, Err(Refusal::AdminScope(manage)));
    }

    /// `Caller::galaxy_space` against a store.
    #[tokio::test]
    async fn the_space_of_a_galaxy_is_found_in_that_galaxy_alone() {
        use openseat_store::testing_galaxies as raw;
        use openseat_store::{conformance, repo::UserRepo as _};
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let config = openseat_types::config::HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
             allow_insecure_cookies = true\n[content]\nmode = \"subdomain\"\n\
             domain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
             [safeguards]\nallow_unprotected = true\n{1}",
            dir.path().display(),
            openseat_store::testing_postgres::database_table_for(dir.path()),
        ))
        .unwrap();
        let app = crate::startup::build(config, None).await.unwrap();
        let store = &app.store;
        let (mut owner, other) = (conformance::user("gown"), conformance::user("other"));
        owner.role = ServerRole::Publisher;
        let galaxies = [GalaxyId::new(), GalaxyId::new()];
        for (id, name) in galaxies.iter().zip(["analytics", "finance"]) {
            raw::insert_galaxy(store, *id, name).await.unwrap();
        }
        for user in [&owner, &other] {
            store.insert_user(user).await.unwrap();
        }
        for (name, galaxy) in [
            ("sales", Some(galaxies[0])),
            ("ledger", Some(galaxies[1])),
            ("mine", None),
        ] {
            let space = conformance::space(name, &owner);
            store.insert_space(&space).await.unwrap();
            if let Some(galaxy) = galaxy {
                raw::give_to_galaxy(store, space.id, galaxy).await.unwrap();
            }
        }
        let member = openseat_store::model::Principal::User(owner.id);
        raw::write_member(store, galaxies[0], member, Some("owner"))
            .await
            .unwrap();
        let held = store.galaxy_roles_of_user(owner.id).await.unwrap();
        let person = |user: &openseat_store::model::User| Principal {
            user: user.clone(),
            galaxies: openseat_auth::permissions::held_galaxies(if user.id == owner.id {
                held.clone()
            } else {
                Vec::new()
            }),
            dashboard: None,
            ..principal(ServerRole::Publisher, None, 0)
        };
        let row: &'static Row = Box::leak(Box::new(Row {
            need: Need::GalaxySpace(Perm::GalaxySpacesTransfer, Perm::SpaceDelete),
            ..*super::super::row_for(&openseat_types::api::galaxies::GET)
        }));
        let caller = |p: Principal| Caller {
            p,
            ctx: Ctx {
                request_id: String::new(),
                client: [127, 0, 0, 1].into(),
                https: false,
            },
            token: String::new(),
            inner: false,
            row,
            mark: RowMark::new(row),
        };
        let mine = caller(person(&owner));
        let (galaxy, space) = mine
            .galaxy_space(&app, "analytics", "sales")
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(galaxy.galaxy.id, galaxies[0]);
        assert_eq!(space.space.name.as_str(), "sales");
        assert!(mine.mark.is_checked());
        // A space of another galaxy, a personal one and none: one answer.
        let mine = caller(person(&owner));
        let mut answers = Vec::new();
        for name in ["ledger", "mine", "nothing", "No Name"] {
            let refused = mine.galaxy_space(&app, "analytics", name).await;
            answers.push(refused.map(|_| ()).unwrap_err().0);
        }
        assert_eq!(answers[0].code, ErrorCode::GalaxySpaceNotIn);
        assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");
        // Who may not open the galaxy is not told of its spaces.
        for (who, galaxy) in [(&owner, "finance"), (&other, "analytics")] {
            let refused = caller(person(who))
                .galaxy_space(&app, galaxy, "sales")
                .await;
            let error = refused.map(|_| ()).unwrap_err().0;
            assert_eq!(error.code, ErrorCode::GalaxyNotFound);
        }
        assert!(!mine.mark.is_checked());
        // A row that names no galaxy gives none.
        let row = super::super::row_for(&openseat_types::api::spaces::LIST);
        let mut wrong = caller(person(&owner));
        wrong.row = row;
        let refused = wrong.galaxy_space(&app, "analytics", "sales").await;
        let error = refused.map(|_| ()).unwrap_err().0;
        assert_eq!(error.code, ErrorCode::AccessUnchecked);
    }
    /// A deployment is told the owner under whom it was allowed, which is the
    /// one of the row that the check read, not of a later one.
    #[test]
    fn a_deployment_carries_the_owner_it_was_allowed_under() {
        let row = super::super::row_for(&openseat_types::api::deployments::CREATE);
        let caller = Caller {
            p: principal(ServerRole::Publisher, None, 0),
            ctx: Ctx {
                request_id: String::new(),
                client: [127, 0, 0, 1].into(),
                https: false,
            },
            token: String::new(),
            inner: false,
            row,
            mark: RowMark::new(row),
        };
        let mut space = openseat_store::conformance::space("sales", &caller.p.user);
        for owner in [
            Owner::User(caller.p.user.id),
            Owner::Galaxy(openseat_types::id::GalaxyId::new()),
        ] {
            space.owner = owner;
            let asked = crate::api::asked(&caller, &space);
            assert_eq!(asked.owner, Some(owner));
            assert_eq!(asked.client, Some(caller.ctx.client));
        }
    }
}
