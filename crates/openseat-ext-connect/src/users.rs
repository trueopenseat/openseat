//! `GET /v1/user`, and the unversioned `users/current` and `me` that R's
//! `connectApiUser()` and `rsconnect-python` 1.28.x read (§2). Each becomes
//! `GET /users/me` of the Hub's API.

use crate::error::ConnectError;
use crate::inner::Caller;
use openseat_types::api::users::{ME, User};
use serde_json::{Value, json};

/// Connect's role for a Hub role.
///
/// By what the account holds when the Hub says it (`permissions`), so that
/// an account that holds a role through a group is named as it acts:
/// `administrator` if it may manage roles (reserved to `admin`),
/// `publisher` if it may create spaces, `viewer` otherwise. An older Hub
/// sends no permissions, and then the role of the account decides.
fn user_role(user: &User) -> &'static str {
    use openseat_types::api::ServerRole;
    if !user.permissions.is_empty() {
        let holds = |name: &str| user.permissions.iter().any(|p| p == name);
        return if holds("server.roles.manage") {
            "administrator"
        } else if holds("server.spaces.create") {
            "publisher"
        } else {
            "viewer"
        };
    }
    match user.role {
        ServerRole::Admin => "administrator",
        ServerRole::Publisher => "publisher",
        ServerRole::Viewer | ServerRole::Unknown => "viewer",
    }
}

/// The caller's user in Connect's form. With `with_id`, also the integer
/// `id` of the unversioned endpoints: the user's number.
pub async fn current(caller: &Caller<'_>, with_id: bool) -> Result<Value, ConnectError> {
    let body = caller.get(ME.path).await?;
    let user: User = serde_json::from_value(body).map_err(|_| unreadable())?;
    let mut out = json!({
        "guid": user.id.to_string(),
        "username": user.name,
        "first_name": "",
        "last_name": "",
        "email": user.email.clone().unwrap_or_default(),
        "user_role": user_role(&user),
        "created_time": user.created_at.to_string(),
        "updated_time": user.updated_at.to_string(),
        "active_time": user.updated_at.to_string(),
        "confirmed": true,
        "locked": false,
    });
    if with_id {
        let number = user.number.ok_or_else(unreadable)?;
        out["id"] = json!(number);
    }
    Ok(out)
}

/// The id of the caller's user, which bounds what one user does at once.
/// An answer without one is refused: nothing is counted under an empty
/// name, which every such caller would share.
pub async fn id(caller: &Caller<'_>) -> Result<String, ConnectError> {
    let body = caller.get(ME.path).await?;
    let user: User = serde_json::from_value(body).map_err(|_| unreadable())?;
    let id = user.id.to_string();
    if id.is_empty() {
        return Err(unreadable());
    }
    Ok(id)
}

fn unreadable() -> ConnectError {
    ConnectError::new(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        crate::error::CODE_OTHER,
        "hub.error: The Hub's account answer could not be read. Try again.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::api::ServerRole;
    use serde_json::json;

    #[test]
    fn a_role_this_release_does_not_know_is_a_viewer_to_connect() {
        let mut user: User = serde_json::from_value(json!({
            "id": "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a61",
            "name": "carol",
            "email": null,
            "role": "log-reader",
            "disabled": false,
            "must_change_password": false,
            "groups": [],
            "revision": 1,
            "created_at": "2026-11-29T12:00:00Z",
            "updated_at": "2026-11-29T12:00:00Z"
        }))
        .unwrap();
        assert_eq!(user.role, ServerRole::Unknown);
        assert_eq!(user_role(&user), "viewer");
        user.role = ServerRole::Admin;
        assert_eq!(user_role(&user), "administrator");
    }

    #[test]
    fn connect_names_roles_by_what_the_account_holds() {
        let mut user: User = serde_json::from_value(json!({
            "id": "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a61",
            "name": "dana",
            "email": null,
            "role": "viewer",
            "disabled": false,
            "must_change_password": false,
            "groups": [],
            "revision": 1,
            "created_at": "2026-11-29T12:00:00Z",
            "updated_at": "2026-11-29T12:00:00Z"
        }))
        .unwrap();
        fn named(user: &mut User, held: &[&str]) -> &'static str {
            user.permissions = held.iter().map(|p| (*p).to_owned()).collect();
            user_role(user)
        }
        let account = ["account.read", "account.tokens", "account.edit"];
        let with = |more: &[&'static str]| -> Vec<&'static str> {
            account.iter().chain(more).copied().collect()
        };
        assert_eq!(
            named(
                &mut user,
                &with(&["server.roles.manage", "server.spaces.create"])
            ),
            "administrator"
        );
        assert_eq!(
            named(&mut user, &with(&["server.spaces.create"])),
            "publisher"
        );
        assert_eq!(
            named(
                &mut user,
                &with(&[
                    "server.users.read",
                    "server.users.manage",
                    "server.spaces.create"
                ])
            ),
            "publisher"
        );
        assert_eq!(named(&mut user, &with(&[])), "viewer");
        // An older Hub sends no permissions: the role decides.
        user.role = ServerRole::Admin;
        assert_eq!(named(&mut user, &[]), "administrator");
    }
}
