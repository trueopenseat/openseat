//! `GET /v1/user`, and the unversioned `users/current` and `me` that R's
//! `connectApiUser()` and `rsconnect-python` 1.28.x read (§2). Each becomes
//! `GET /users/me` of the Hub's API.

use crate::error::ConnectError;
use crate::inner::Caller;
use openseat_types::api::users::{ME, User};
use serde_json::{Value, json};

/// Connect's role for a Hub role.
fn user_role(user: &User) -> &'static str {
    use openseat_types::api::ServerRole;
    match user.role {
        ServerRole::Admin => "administrator",
        ServerRole::Publisher => "publisher",
        ServerRole::Viewer => "viewer",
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
