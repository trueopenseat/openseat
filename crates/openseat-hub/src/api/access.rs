//! Who may open and change a space.

use super::spaces::check_visibility;
use super::{ApiResult, Caller, IfMatch, Json, Role, invalid, ok, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model::{self, Principal, SpaceRole as StoredRole};
use openseat_store::repo::{AccessRepo, GroupRepo, UserRepo};
use openseat_types::api::access::{Access, AccessRule, PutAccess};
use openseat_types::api::tokens::Needed;
use openseat_types::api::{PrincipalKind, SpaceRole};
use std::sync::Arc;

fn role_out(role: StoredRole) -> SpaceRole {
    match role {
        StoredRole::Owner => SpaceRole::Owner,
        StoredRole::Collaborator => SpaceRole::Collaborator,
        StoredRole::Viewer => SpaceRole::Viewer,
    }
}

fn role_in(role: SpaceRole) -> StoredRole {
    match role {
        SpaceRole::Owner => StoredRole::Owner,
        SpaceRole::Collaborator => StoredRole::Collaborator,
        SpaceRole::Viewer => StoredRole::Viewer,
    }
}

pub(super) async fn access_out(
    app: &App,
    space: &model::Space,
    rules: Vec<model::AccessRule>,
) -> ApiResult<Access> {
    let mut listed = Vec::with_capacity(rules.len());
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
            listed.push(AccessRule {
                principal_kind,
                principal,
                role: role_out(rule.role),
            });
        }
    }
    listed.sort_by(|a, b| {
        (a.principal_kind as u8, &a.principal).cmp(&(b.principal_kind as u8, &b.principal))
    });
    Ok(Access {
        visibility: space.visibility,
        rules: listed,
        revision: space.revision,
    })
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    Ok(ok(&access_out(&app, &granted.space, granted.rules).await?))
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<PutAccess>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    check_visibility(&app, body.visibility)?;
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
        rules.push((principal, role_in(rule.role)));
    }
    let space = app
        .auth
        .set_access(
            &caller.p,
            granted.space.id,
            revision,
            body.visibility,
            &rules,
        )
        .await?;
    app.space_changed(&space);
    let stored = app.store.list_access_rules(space.id).await?;
    Ok(ok(&access_out(&app, &space, stored).await?))
}
