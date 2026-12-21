//! Who may open and change a space.

use super::spaces::check_visibility;
use super::{ApiResult, Caller, IfMatch, Json, Role, invalid, ok, space_for, unknown_role};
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
        StoredRole::Unknown => SpaceRole::Unknown,
    }
}

/// The stored role of a role in a body. A role this Hub does not know is
/// refused.
pub(super) fn role_in(role: SpaceRole) -> ApiResult<StoredRole> {
    match role {
        SpaceRole::Owner => Ok(StoredRole::Owner),
        SpaceRole::Collaborator => Ok(StoredRole::Collaborator),
        SpaceRole::Viewer => Ok(StoredRole::Viewer),
        SpaceRole::Unknown => Err(unknown_role("space")),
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
    // A read: the scope `read` is enough (DB-35); the owner role is still needed.
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Read).await?;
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
    let granted = space_for(app, &caller.p, name, Role::Owner, Needed::Deploy).await?;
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
        rules.push((principal, role_in(rule.role)?));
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
    Ok(ok(&access_out(app, &space, stored).await?))
}
