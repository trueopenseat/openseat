//! Who may open and change a space.

use super::spaces::check_visibility;
use super::{ApiResult, Caller, IfMatch, Json, invalid, ok, unknown_role};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model::{self, Principal, SpaceRole as StoredRole};
use openseat_store::repo::{AccessRepo, GroupRepo, StoreError, UserRepo};
use openseat_types::api::PrincipalKind;
use openseat_types::api::access::{Access, AccessRule, PutAccess};
use std::sync::Arc;

/// The name of a space role, by the roles now.
fn space_name(app: &App, role: StoredRole) -> ApiResult<String> {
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
            // A rule bound to a galaxy gives nothing in this release, so it
            // is shown apart from those that do.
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
        revision: space.revision,
    })
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    // A read: the scope `read` is enough (DB-35); the owner role is still needed.
    let granted = caller.space(&app, &name).await?;
    Ok(ok(&access_out(&app, &granted.space, granted.rules).await?))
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

fn principal_id(principal: &Principal) -> String {
    match principal {
        Principal::User(id) => id.to_string(),
        Principal::Group(id) => id.to_string(),
    }
}

/// [`put`] for a review: each name of a rule that the review noted by id is
/// resolved once, and the id it resolves to is compared with the noted one
/// and is the one written, so that the check and the write are one step
/// (DB-31 (5)). A name that now stands for another id is refused with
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
    // GX2: C4 ends a rule bound to a galaxy. Until then no space has one, and
    // the request is not answered as if it had been done.
    if !body.end_bound.is_empty() {
        return Err(invalid(
            "This release cannot end a rule bound to a galaxy.".to_owned(),
        ));
    }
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
        let principal = match rule.principal_kind {
            PrincipalKind::User => app
                .store
                .user_by_name(&rule.principal)
                .await?
                .map(|u| Principal::User(u.id)),
            PrincipalKind::Group => app
                .store
                .group_by_name(&rule.principal)
                .await?
                .map(|g| Principal::Group(g.id)),
        };
        if let Some(n) = noted
            .iter()
            .find(|n| n.kind == rule.principal_kind && n.name == rule.principal)
            && principal.as_ref().map(principal_id).as_deref() != Some(n.id.as_str())
        {
            return Err(openseat_types::error::Error::new(
                openseat_types::error::ErrorCode::ReviewObjectChanged,
                "a name of this review stands for another account than it did",
            )
            .into());
        }
        let Some(principal) = principal else {
            return Err(invalid(format!(
                "There is no {} `{}`; a rule names an existing user or group.",
                if rule.principal_kind == PrincipalKind::User {
                    "user"
                } else {
                    "group"
                },
                rule.principal
            )));
        };
        rules.push((principal, space_named(app, &rule.role)?));
    }
    let space = app
        .auth
        .set_access(
            &caller.p,
            granted.space.id,
            revision,
            body.visibility,
            &rules,
            &[],
        )
        .await?;
    app.space_changed(&space);
    let stored = app.store.list_access_rules(space.id).await?;
    Ok(ok(&access_out(app, &space, stored).await?))
}
