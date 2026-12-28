//! Who may open and change a space.

use super::reviews::another_object;
use super::route_table::check::Granted;
use super::spaces::check_visibility;
use super::{ApiResult, Caller, IfMatch, Json, invalid, ok, unknown_role};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model::{self, Principal, SpaceRole as StoredRole};
use openseat_store::repo::{AccessRepo, GalaxyRepo, GroupRepo, StoreError, UserRepo};
use openseat_types::api::PrincipalKind;
use openseat_types::api::access::{Access, AccessRule, AccessSource, PutAccess};
use openseat_types::id::GalaxyId;
use openseat_types::project::Visibility;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// The name of a space role, by the roles now.
pub(super) fn space_name(app: &App, role: StoredRole) -> ApiResult<String> {
    let roles = app.auth.roles()?;
    Ok(role
        .key()
        .and_then(|key| roles.space(&key).map(|entry| entry.name.clone()))
        .unwrap_or_else(|| "unknown".to_owned()))
}

/// The stored role of a space role named in a body.
pub(super) fn space_named(app: &App, name: &str) -> ApiResult<StoredRole> {
    let roles = app.auth.roles()?;
    roles
        .space_by_name(name)
        .and_then(|entry| StoredRole::parse(&entry.key))
        .ok_or_else(|| unknown_role("space"))
}

pub(super) async fn access_out(
    app: &App,
    space: &model::Space,
    rules: Vec<model::AccessRule>,
) -> ApiResult<Access> {
    let mut listed = Vec::with_capacity(rules.len());
    let mut galaxy_bound = Vec::new();
    for rule in rules {
        let (principal_kind, principal) = match rule.principal {
            Principal::User(id) => (
                PrincipalKind::User,
                app.store.user(id).await?.map(|u| u.name),
            ),
            Principal::Group(id) => (
                PrincipalKind::Group,
                app.store.group(id).await?.map(|g| g.name),
            ),
        };
        // A rule whose user or group went away meanwhile grants nothing.
        if let Some(principal) = principal {
            // A rule bound to a galaxy counts while its account is a member
            // of the galaxy (DL-12). It is shown apart: a list that is saved
            // without it keeps it.
            let list = if rule.galaxy_bound {
                &mut galaxy_bound
            } else {
                &mut listed
            };
            list.push(AccessRule {
                principal_kind,
                principal,
                role: space_name(app, rule.role)?,
            });
        }
    }
    for list in [&mut listed, &mut galaxy_bound] {
        list.sort_by(|a, b| {
            (a.principal_kind as u8, &a.principal).cmp(&(b.principal_kind as u8, &b.principal))
        });
    }
    // The server roles whose every-space role reaches this space.
    let every_space_roles = app
        .auth
        .roles()?
        .server_roles()
        .filter(|entry| !entry.every_space.is_empty())
        .map(|entry| entry.name.clone())
        .collect();
    Ok(Access {
        visibility: space.visibility,
        rules: listed,
        galaxy_bound,
        every_space_roles,
        sources: Vec::new(),
        revision: space.revision,
    })
}

/// The access with its sources, as the answer to the caller. Who the members
/// of the galaxy are is for who may open it (`galaxy.open`): to every other
/// reader of the access it says nothing of them, nor whether the account of a
/// bound rule is one.
async fn access_to(
    app: &App,
    caller: &Caller,
    space: &model::Space,
    rules: Vec<model::AccessRule>,
) -> ApiResult<Access> {
    let store = &app.store;
    let galaxy = caller.opened_galaxy(app, space).map(|(id, _)| id);
    let (mut asleep, mut off) = (HashSet::new(), HashSet::new());
    for rule in &rules {
        let Principal::User(id) = rule.principal else {
            continue;
        };
        let Some(user) = store.user(id).await? else {
            continue;
        };
        if let Some(galaxy) = galaxy.filter(|_| rule.galaxy_bound) {
            let held = store.galaxy_roles_of_user(id).await?;
            if held.iter().all(|(of, _)| *of != galaxy) {
                asleep.insert(user.name.clone());
            }
        }
        if user.disabled {
            off.insert(user.name);
        }
    }
    // A group may have the name of an account.
    let disabled = |rule: &AccessRule| {
        rule.principal_kind == PrincipalKind::User && off.contains(&rule.principal)
    };
    let mut access = access_out(app, space, rules).await?;
    let own = access.rules.iter().map(|rule| AccessSource::Rule {
        principal_kind: rule.principal_kind,
        principal: rule.principal.clone(),
        space_role: rule.role.clone(),
        disabled: disabled(rule),
    });
    let bound = access
        .galaxy_bound
        .iter()
        .map(|rule| AccessSource::BoundRule {
            principal_kind: rule.principal_kind,
            principal: rule.principal.clone(),
            space_role: rule.role.clone(),
            asleep: asleep.contains(&rule.principal),
            disabled: disabled(rule),
        });
    let mut sources: Vec<_> = own.chain(bound).collect();
    if let Some(galaxy) = galaxy {
        sources.extend(of_members(app, galaxy).await?);
    }
    if access.visibility != Visibility::Private {
        sources.push(AccessSource::Visibility {
            visibility: access.visibility,
            space_role: space_name(app, StoredRole::Viewer)?,
        });
    }
    access.sources = sources;
    Ok(access)
}

/// What the members of the galaxy hold in its spaces: each galaxy role with
/// the number of the accounts that have it by themselves and are not disabled,
/// then the groups, both by name. A role that gives nothing in a space is left
/// out.
async fn of_members(app: &App, galaxy: GalaxyId) -> ApiResult<Vec<AccessSource>> {
    let roles = app.auth.roles()?;
    // Read once, not for each member.
    let users = app.store.list_users().await?;
    let enabled: HashSet<_> = users.iter().filter(|u| !u.disabled).map(|u| u.id).collect();
    let named = app.store.list_groups().await?;
    let named: HashMap<_, _> = named.into_iter().map(|g| (g.id, g.name)).collect();
    let mut accounts: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut groups = BTreeMap::new();
    for member in app.store.galaxy_members(galaxy).await? {
        let Some(entry) = roles.galaxy(&member.role) else {
            continue;
        };
        let Some(gives) = entry.space_role.as_ref().and_then(|key| roles.space(key)) else {
            continue;
        };
        let role = (entry.name.clone(), gives.name.clone());
        match member.principal {
            Principal::User(id) => {
                if enabled.contains(&id) {
                    *accounts.entry(role).or_default() += 1;
                }
            }
            Principal::Group(id) => {
                if let Some(group) = named.get(&id) {
                    groups.insert(group.clone(), role);
                }
            }
        }
    }
    let accounts =
        accounts.into_iter().map(
            |((galaxy_role, space_role), holders)| AccessSource::GalaxyRole {
                galaxy_role,
                holders,
                space_role,
            },
        );
    let groups = groups
        .into_iter()
        .map(|(group, (galaxy_role, space_role))| AccessSource::Group {
            group,
            galaxy_role,
            space_role,
        });
    Ok(accounts.chain(groups).collect())
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    // A read: the scope `read` is enough (DB-35); the owner role is still needed.
    let granted = caller.space(&app, &name).await?;
    let Granted { space, rules } = granted;
    Ok(ok(&access_to(&app, &caller, &space, rules).await?))
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<PutAccess>,
) -> ApiResult<Response> {
    put_noting(&app, &caller, &name, revision, body, &[]).await
}

/// The user or group with this name.
async fn principal_named(
    app: &App,
    kind: PrincipalKind,
    name: &str,
) -> ApiResult<Option<Principal>> {
    Ok(match kind {
        PrincipalKind::User => {
            let user = app.store.user_by_name(name).await?;
            user.map(|user| Principal::User(user.id))
        }
        PrincipalKind::Group => {
            let group = app.store.group_by_name(name).await?;
            group.map(|group| Principal::Group(group.id))
        }
    })
}

fn no_principal(kind: PrincipalKind, name: &str) -> super::ApiError {
    invalid(format!(
        "There is no {} `{name}`; a rule names an existing user or group.",
        match kind {
            PrincipalKind::User => "user",
            PrincipalKind::Group => "group",
        }
    ))
}

fn principal_id(principal: &Principal) -> String {
    match principal {
        Principal::User(id) => id.to_string(),
        Principal::Group(id) => id.to_string(),
    }
}

/// The user or group with this name, which is the one a review noted under it.
async fn as_noted(
    app: &App,
    kind: PrincipalKind,
    name: &str,
    noted: &[super::reviews::Noted],
) -> ApiResult<Principal> {
    let principal = principal_named(app, kind, name).await?;
    if let Some(n) = noted.iter().find(|n| n.kind == kind && n.name == name)
        && principal.as_ref().map(principal_id).as_deref() != Some(n.id.as_str())
    {
        return Err(another_object().into());
    }
    principal.ok_or_else(|| no_principal(kind, name))
}

/// [`put`] for a review: each name that the review noted by id, of a rule and
/// of a rule that ends, is resolved once, and the id it resolves to is
/// compared with the noted one and is the one written, so that the check and
/// the write are one step (DB-31 (5)). A name that now stands for another id is refused with
/// `review.object_changed` and nothing is written.
pub async fn put_noting(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    revision: i64,
    body: PutAccess,
    noted: &[super::reviews::Noted],
) -> ApiResult<Response> {
    let granted = caller.space(app, name).await?;
    // Before any check: each reads the space, and a revision ahead of it
    // would be written on once a writer they did not see reached it.
    if granted.space.revision != revision {
        return Err(StoreError::Conflict.into());
    }
    check_visibility(app, body.visibility)?;
    // A space with one instance per user cannot be opened to visitors
    // who are not signed in.
    app.deployer
        .check_visibility(granted.space.id, body.visibility)
        .await?;
    let mut rules = Vec::with_capacity(body.rules.len());
    for rule in &body.rules {
        let principal = as_noted(app, rule.principal_kind, &rule.principal, noted).await?;
        rules.push((principal, space_named(app, &rule.role)?));
    }
    let mut end_bound = Vec::with_capacity(body.end_bound.len());
    for ended in &body.end_bound {
        end_bound.push(as_noted(app, ended.principal_kind, &ended.principal, noted).await?);
    }
    let space = app
        .auth
        .set_access(
            &caller.p,
            granted.space.id,
            revision,
            body.visibility,
            &rules,
            &end_bound,
        )
        .await?;
    app.space_changed(&space);
    let stored = app.store.list_access_rules(space.id).await?;
    Ok(ok(&access_to(app, caller, &space, stored).await?))
}
