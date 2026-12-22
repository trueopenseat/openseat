//! Integrations, which an administrator registers, and the connections
//! users make to them (stage 2b).

use super::{ApiResult, Caller, Json, Query, created, no_content, not_found, ok};
use crate::safeguards::Asked;
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::{IntegrationRepo, StoreError, UserRepo};
use openseat_types::api::Timestamp;
use openseat_types::api::integrations::{
    Connection, CreateIntegration, DiscoverIntegration, Endpoints, Integration, IntegrationKind,
    Template, UpdateIntegration,
};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::IntegrationId;
use openseat_types::permissions::Perm;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

/// The longest name, display name, client id, scope and field name.
const MAX_LEN: usize = 255;
/// The most scopes.
const MAX_SCOPES: usize = 50;

fn bad(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::IntegrationInvalid, message)
}

/// Whether an integration's name is usable in a path: lower-case letters,
/// digits and `-`, beginning with a letter, at most 40.
pub fn name_problem(name: &str) -> Option<String> {
    // `POST /integrations/discover` is a route of its own; a name that is
    // the same word would be unreachable by `GET` and the other methods.
    let ok = name != "discover"
        && !name.is_empty()
        && name.len() <= 40
        && name.as_bytes()[0].is_ascii_lowercase()
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    (!ok).then(|| {
        format!(
            "`{name}` is not a usable integration name: lower-case letters, digits and `-`, \
             beginning with a letter, at most 40"
        )
    })
}

fn text_problem(what: &str, text: &str) -> Option<String> {
    (text.is_empty() || text.len() > MAX_LEN || text.chars().any(char::is_control))
        .then(|| format!("`{what}` must have 1 to {MAX_LEN} characters and no control characters"))
}

fn scopes_problem(scopes: &[String]) -> Option<String> {
    if scopes.len() > MAX_SCOPES {
        return Some(format!("at most {MAX_SCOPES} scopes"));
    }
    scopes.iter().find_map(|s| {
        (s.is_empty()
            || s.len() > MAX_LEN
            || !s
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\'))
        .then(|| format!("the scope `{s}` is not one a service could take"))
    })
}

pub fn integration_out(app: &App, i: &model::Integration, connections: Option<u64>) -> Integration {
    Integration {
        name: i.name.clone(),
        display_name: i.display_name.clone(),
        template: i.template,
        kind: i.kind,
        base_url: i.base_url.clone(),
        endpoints: i.endpoints.clone(),
        client_id: i.client_id.clone(),
        scopes: i.scopes.clone(),
        redirect_uri: app.integrations.redirect_uri(&i.name),
        connections,
        created_at: Timestamp::from_millis(i.created_at),
    }
}

pub async fn by_name(app: &App, name: &str) -> ApiResult<model::Integration> {
    app.store.integration_by_name(name).await?.ok_or_else(|| {
        Error::new(
            ErrorCode::IntegrationNotFound,
            format!("There is no integration named `{name}`."),
        )
        .into()
    })
}

pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    let admin = caller.holds(Perm::ServerIntegrationsManage);
    let mut out = Vec::new();
    for i in app.store.list_integrations().await? {
        let count = if admin {
            Some(app.store.count_connections(i.id).await?)
        } else {
            None
        };
        out.push(integration_out(&app, &i, count));
    }
    Ok(ok(&out))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let i = by_name(&app, &name).await?;
    let count = if caller.holds(Perm::ServerIntegrationsManage) {
        Some(app.store.count_connections(i.id).await?)
    } else {
        None
    };
    Ok(ok(&integration_out(&app, &i, count)))
}

/// `GET /integrations/discover?url=`: reads the metadata of the service at the
/// address and answers what the form of an `oauth2` integration takes from
/// it. Stores nothing.
pub async fn discover(
    State(app): State<Arc<App>>,
    _caller: Caller,
    Query(body): Query<DiscoverIntegration>,
) -> ApiResult<Response> {
    use openseat_integrations::discovery::{DiscoverError, discover};
    match discover(app.integrations.outbound(), &body.url).await {
        Ok(found) => Ok(ok(&found)),
        Err(DiscoverError::Invalid(why)) => Err(bad(why).into()),
        Err(DiscoverError::Failed(why)) => {
            Err(Error::new(ErrorCode::IntegrationDiscoveryFailed, why).into())
        }
    }
}

/// Checks a request to create an integration and makes the row, without
/// its sealed secret.
fn new_integration(body: &CreateIntegration, now: i64) -> Result<model::Integration, Error> {
    if let Some(why) = name_problem(&body.name) {
        return Err(bad(why));
    }
    let display_name = body
        .display_name
        .clone()
        .unwrap_or_else(|| body.name.clone());
    for (what, text) in [
        ("display_name", &display_name),
        ("client_id", &body.client_id),
    ] {
        if let Some(why) = text_problem(what, text) {
            return Err(bad(why));
        }
    }
    if body.client_secret.is_empty() || body.client_secret.expose().len() > 4096 {
        return Err(bad("`client_secret` must have 1 to 4096 characters"));
    }
    if let Some(why) = scopes_problem(&body.scopes) {
        return Err(bad(why));
    }
    if body.kind == IntegrationKind::Service && body.template != Template::Oauth2 {
        return Err(bad(
            "only an `oauth2` integration may be of kind `service`; GitHub and GitLab \
             integrations are of kind `user`",
        ));
    }
    let oauth2_fields = [
        ("authorize_url", &body.authorize_url),
        ("token_url", &body.token_url),
        ("userinfo_url", &body.userinfo_url),
        ("revoke_url", &body.revoke_url),
        ("account_id_field", &body.account_id_field),
        ("account_name_field", &body.account_name_field),
    ];
    if body.template != Template::Oauth2
        && let Some((field, _)) = oauth2_fields.iter().find(|(_, v)| v.is_some())
    {
        return Err(bad(format!("`{field}` is for the `oauth2` template only")));
    }
    if body.template != Template::Gitlab && body.base_url.is_some() {
        return Err(bad("`base_url` is for the `gitlab` template only"));
    }
    let endpoints = if body.template == Template::Oauth2 {
        let (Some(authorize_url), Some(token_url)) = (&body.authorize_url, &body.token_url) else {
            return Err(bad(
                "an `oauth2` integration needs `authorize_url` and `token_url`",
            ));
        };
        if body.kind == IntegrationKind::User && body.userinfo_url.is_none() {
            return Err(bad(
                "an `oauth2` integration of kind `user` needs `userinfo_url`, to know whose \
                 account a connection is",
            ));
        }
        for (field, value) in [
            ("account_id_field", &body.account_id_field),
            ("account_name_field", &body.account_name_field),
        ] {
            if let Some(v) = value
                && let Some(why) = text_problem(field, v)
            {
                return Err(bad(why));
            }
        }
        Some(Endpoints {
            authorize_url: authorize_url.clone(),
            token_url: token_url.clone(),
            userinfo_url: body.userinfo_url.clone(),
            revoke_url: body.revoke_url.clone(),
            account_id_field: body.account_id_field.clone(),
            account_name_field: body.account_name_field.clone(),
        })
    } else {
        None
    };
    if body.template == Template::Gitlab && body.base_url.is_none() {
        return Err(bad(
            "a `gitlab` integration needs `base_url`, the server's https address",
        ));
    }
    let base_url = body
        .base_url
        .as_ref()
        .map(|u| u.trim_end_matches('/').to_owned());
    let row = model::Integration {
        id: IntegrationId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: body.name.clone(),
        display_name,
        template: body.template,
        kind: body.kind,
        base_url,
        endpoints,
        client_id: body.client_id.clone(),
        client_secret_key_id: String::new(),
        client_secret_ciphertext: Vec::new(),
        scopes: body.scopes.clone(),
    };
    Ok(row)
}

/// What `create` refuses before the client secret is sealed and the row
/// stored: the body, the operator's rule for an unprotected backend (C67),
/// and the addresses the template builds (https only, and no host that is
/// private without the operator's leave). Writes nothing. Returns the row,
/// without its sealed secret.
pub(super) async fn checked_new(
    app: &App,
    body: &CreateIntegration,
    now: i64,
) -> ApiResult<model::Integration> {
    // C67: before the client secret is sealed or the row stored.
    app.refuse_unprotected(None, Asked::Integration)?;
    let row = new_integration(body, now)?;
    let service = app.integrations.service(&row)?;
    for host in service.hosts() {
        if let Some(why) = app.integrations.outbound().host_problem(&host).await {
            return Err(bad(why).into());
        }
    }
    Ok(row)
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<CreateIntegration>,
) -> ApiResult<Response> {
    let now = app.now();
    let mut row = checked_new(&app, &body, now).await?;
    app.integrations
        .seal_client_secret(&mut row, &body.client_secret)?;
    match app.store.insert_integration(&row).await {
        Ok(()) => {}
        Err(StoreError::NameTaken) => {
            return Err(Error::new(
                ErrorCode::ConflictNameTaken,
                format!("There is already an integration named `{}`.", row.name),
            )
            .into());
        }
        Err(e) => return Err(e.into()),
    }
    app.events.record(
        Event::new("integration.created", now)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({
                "integration": row.name,
                "template": row.template.as_str(),
                "kind": row.kind.as_str(),
            })),
    );
    Ok(created(&integration_out(&app, &row, Some(0))))
}

/// What `update` refuses in the body, before it reads anything: the text of
/// the display name, the operator's rule for an unprotected backend (C67)
/// and the length of a new client secret, the scopes. Writes nothing.
pub(super) fn check_update(app: &App, body: &UpdateIntegration) -> ApiResult<()> {
    if let Some(display_name) = &body.display_name
        && let Some(why) = text_problem("display_name", display_name)
    {
        return Err(bad(why).into());
    }
    if let Some(secret) = &body.client_secret {
        // C67: replacing the client secret stores a new one.
        app.refuse_unprotected(None, Asked::Integration)?;
        if secret.is_empty() || secret.expose().len() > 4096 {
            return Err(bad("`client_secret` must have 1 to 4096 characters").into());
        }
    }
    if let Some(scopes) = &body.scopes
        && let Some(why) = scopes_problem(scopes)
    {
        return Err(bad(why).into());
    }
    Ok(())
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<UpdateIntegration>,
) -> ApiResult<Response> {
    update_expecting(&app, &caller, &name, &body, None).await
}

/// The integration as a review noted it: its id and revision. One that is
/// another now (changed, or made again under the name) is refused with
/// `review.object_changed`.
pub(super) fn refuse_if_changed(
    row: &model::Integration,
    expect: Option<(IntegrationId, i64)>,
) -> ApiResult<()> {
    if let Some((id, revision)) = expect
        && (row.id != id || row.revision != revision)
    {
        return Err(Error::new(
            ErrorCode::ReviewObjectChanged,
            format!(
                "The integration {} changed after this review was prepared, so the review makes \
                 nothing of what it shows. Prepare the change again.",
                crate::api::reviews::visible(&row.name)
            ),
        )
        .into());
    }
    Ok(())
}

/// `update`, on the integration `expect` names (a review's) where given.
pub(super) async fn update_expecting(
    app: &App,
    caller: &Caller,
    name: &str,
    body: &UpdateIntegration,
    expect: Option<(IntegrationId, i64)>,
) -> ApiResult<Response> {
    let mut row = by_name(app, name).await?;
    refuse_if_changed(&row, expect)?;
    check_update(app, body)?;
    let mut changed = Vec::new();
    if let Some(display_name) = &body.display_name {
        row.display_name = display_name.clone();
        changed.push("display_name");
    }
    if let Some(secret) = &body.client_secret {
        app.integrations.seal_client_secret(&mut row, secret)?;
        changed.push("client_secret");
    }
    let mut scopes_changed = false;
    if let Some(scopes) = &body.scopes {
        let (mut old, mut new) = (row.scopes.clone(), scopes.clone());
        old.sort();
        new.sort();
        scopes_changed = old != new;
        row.scopes = scopes.clone();
        changed.push("scopes");
    }
    let now = app.now();
    let stored = app
        .store
        .update_integration(&row, scopes_changed, now)
        .await?;
    app.events.record(
        Event::new("integration.updated", now)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({
                "integration": stored.name,
                "changed": changed,
                "reconnect_needed": scopes_changed,
            })),
    );
    let count = app.store.count_connections(stored.id).await?;
    Ok(ok(&integration_out(app, &stored, Some(count))))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    delete_expecting(&app, &caller, &name, None).await
}

/// `delete`, of the integration `expect` names (a review's) where given.
pub(super) async fn delete_expecting(
    app: &App,
    caller: &Caller,
    name: &str,
    expect: Option<(IntegrationId, i64)>,
) -> ApiResult<Response> {
    let row = by_name(app, name).await?;
    refuse_if_changed(&row, expect)?;
    let removed = app.integrations.remove(&row).await?;
    app.events.record(
        Event::new("integration.removed", app.now())
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({
                "integration": row.name,
                "connections": removed,
            })),
    );
    Ok(no_content())
}

pub async fn my_connections(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    let mut out = Vec::new();
    for c in app.store.list_connections_of_user(caller.user_id()).await? {
        if let Some(i) = app.store.integration(c.integration_id).await? {
            out.push(connection_out(&i, &c));
        }
    }
    out.sort_by(|a, b| a.integration.cmp(&b.integration));
    Ok(ok(&out))
}

pub fn connection_out(i: &model::Integration, c: &model::Connection) -> Connection {
    Connection {
        integration: i.name.clone(),
        account: c.account_name.clone(),
        granted_scopes: c.granted_scopes.clone(),
        state: c.state,
        connected_at: Timestamp::from_millis(c.connected_at),
    }
}

async fn disconnect(
    app: &App,
    caller: &Caller,
    user: model::User,
    name: &str,
) -> ApiResult<Response> {
    let i = by_name(app, name).await?;
    if !app.integrations.disconnect(user.id, &i).await? {
        return Err(not_found("connection to this integration"));
    }
    app.events.record(
        Event::new("connection.removed", app.now())
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({ "integration": i.name, "user": user.name })),
    );
    Ok(no_content())
}

pub async fn disconnect_mine(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(integration): Path<String>,
) -> ApiResult<Response> {
    disconnect(&app, &caller, caller.p.user.clone(), &integration).await
}

pub async fn disconnect_user(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((user, integration)): Path<(String, String)>,
) -> ApiResult<Response> {
    let user = app
        .store
        .user_by_name(&user)
        .await?
        .ok_or_else(|| not_found("user with this name"))?;
    disconnect(&app, &caller, user, &integration).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_path_safe() {
        for good in ["github", "gitlab-internal", "a1"] {
            assert_eq!(name_problem(good), None, "{good}");
        }
        for bad in [
            "",
            "GitHub",
            "1a",
            "-a",
            "a-",
            "a_b",
            "a/b",
            "a.b",
            &"a".repeat(41),
        ] {
            assert!(name_problem(bad).is_some(), "{bad:?}");
        }
    }
}
