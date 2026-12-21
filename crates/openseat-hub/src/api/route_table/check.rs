//! The check of a row: [`decide`] is a pure function of the need, the facts
//! about the caller and the place the request is about.

use super::Need;
use crate::api::{ApiError, forbidden, not_found};
use openseat_types::id::SpaceName;
use openseat_types::permissions::{Perm, PermSet, RoleKind, ScopeGrant, seeded};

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
    NotHeld { owner: bool },
    Scope,
    Administrator,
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
            Refusal::NotHeld { owner } => forbidden(format!(
                "You must be {} of space `{space}` to do this. Ask an owner of the space.",
                if owner { "an owner" } else { "a collaborator" }
            )),
            Refusal::Scope => forbidden(
                "This token's scopes do not cover the request. Create a token with the scope it \
                 needs, or sign in again with `openseat login`.",
            ),
            Refusal::Administrator => forbidden(
                "Only an administrator, with a token that has the `admin` scope, may do this. \
                 Sign in with `openseat login --admin`.",
            ),
            Refusal::Publisher => forbidden(
                "Creating a space needs the server role `publisher`. Ask an administrator.",
            ),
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
                Err(Refusal::Scope)
            }
        }
        Need::Server(p) => {
            opens(facts, at)?;
            let creates = p == Perm::ServerSpacesCreate;
            if !facts.server.contains(p) {
                return Err(if creates {
                    Refusal::Publisher
                } else {
                    Refusal::Administrator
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
                    Refusal::Scope
                } else {
                    Refusal::Administrator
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
                });
            }
            if !facts.grant.covers(Some(name)).contains(p) {
                return Err(Refusal::Scope);
            }
            Ok(())
        }
        Need::OwnerPerson { scope } => {
            let Where::Space(_) = at else {
                return Err(Refusal::NotFound);
            };
            opens(facts, at)?;
            if !facts.grant.covers(name).contains(scope) {
                return Err(Refusal::Scope);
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
