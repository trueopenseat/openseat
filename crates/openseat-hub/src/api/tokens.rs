//! Tokens: the caller's own, and others' for administrators.

use super::{
    ApiResult, Caller, Json, Query, created, invalid, no_content, not_found, ok, page, user_name,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::token::{NewToken, parse_asked_scopes};
use openseat_store::model;
use openseat_store::repo::{RoleRepo, UserRepo};
use openseat_types::api::tokens::{
    CreateToken, ScopeEntry, Token, TokenForm, TokenListQuery, TokenScope, TokenShown,
};
use openseat_types::api::{Page, Timestamp};
use openseat_types::id::TokenId;
use openseat_types::permissions::RoleKind;
use std::collections::HashMap;
use std::sync::Arc;

/// The names of the roles by key, read only when an entry names one.
pub(crate) async fn role_names(app: &App, tokens: &[&model::Token]) -> ApiResult<RoleNames> {
    let names_a_role = tokens
        .iter()
        .flat_map(|token| &token.scopes)
        .filter_map(|text| ScopeEntry::parse_stored(text).ok())
        .any(|entry| entry.role().is_some());
    let mut names = RoleNames::new();
    if names_a_role {
        for role in app.store.list_roles().await? {
            names.insert((role.kind, role.key), role.name);
        }
    }
    Ok(names)
}

pub(crate) type RoleNames = HashMap<(RoleKind, String), String>;

/// A stored entry as text, its role by name; as it is stored where this
/// release or the roles do not know it.
pub(crate) fn entry_text(stored: &str, names: &RoleNames) -> String {
    let Ok(mut entry) = ScopeEntry::parse_stored(stored) else {
        return stored.to_owned();
    };
    if let Some((kind, key)) = entry.role()
        && let Some(name) = names.get(&(kind, key.to_owned()))
    {
        match &mut entry {
            ScopeEntry::SpaceRole { role, .. } | ScopeEntry::ServerRole { role } => {
                role.clone_from(name);
            }
            ScopeEntry::Word(_) | ScopeEntry::Perm { .. } => {}
        }
    }
    entry.to_string()
}

fn token_out(token: model::Token, user: String, value: Option<String>, names: &RoleNames) -> Token {
    let entries = token.scopes.iter().map(|s| entry_text(s, names)).collect();
    Token {
        entries,
        id: token.id,
        user,
        label: token.label,
        // The words alone: what an older command line can read (D3).
        scopes: token
            .scopes
            .iter()
            .filter_map(|s| s.parse::<TokenScope>().ok())
            .collect(),
        expires_at: Timestamp::from_millis(token.expires_at),
        last_used_at: token.last_used_at.map(Timestamp::from_millis),
        created_at: Timestamp::from_millis(token.created_at),
        value,
        form: token.form,
    }
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<TokenListQuery>,
) -> ApiResult<Response> {
    let (user_id, name) = match &query.user {
        Some(name) => {
            let user = app
                .store
                .user_by_name(name)
                .await?
                .ok_or_else(|| not_found("user with this name"))?;
            if user.id != caller.user_id() {
                caller.case(None, "another account's", "")?;
            }
            (Some(user.id), user.name)
        }
        None => (None, caller.p.user.name.clone()),
    };
    let tokens = app.auth.list_tokens(&caller.p, user_id).await?;
    let page = page(
        tokens,
        |t| t.id.to_string(),
        query.after.as_deref(),
        query.limit,
    )?;
    let names = role_names(&app, &page.items.iter().collect::<Vec<_>>()).await?;
    Ok(ok(&Page {
        items: page
            .items
            .into_iter()
            .map(|t| token_out(t, name.clone(), None, &names))
            .collect(),
        next: page.next,
    }))
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<CreateToken>,
) -> ApiResult<Response> {
    if body.form == TokenForm::Connect {
        return create_connect(&app, &caller, body).await;
    }
    if body.scopes.is_empty() {
        return Err(invalid(
            "Give the token at least one scope: `read`, `deploy`, `deploy:<space>`, `run`, \
             `run:<space>` or `admin`.",
        ));
    }
    let user = match &body.user {
        Some(name) => {
            let found = app
                .store
                .user_by_name(name)
                .await?
                .ok_or_else(|| not_found("user with this name"))?;
            if found.id != caller.user_id() {
                caller.case(None, "another account's", "")?;
            }
            Some(found.id)
        }
        None => None,
    };
    let scopes = parse_asked_scopes(&body.scopes)?;
    let issued = app
        .auth
        .create_token(
            &caller.p,
            NewToken {
                label: body.label,
                scopes,
                expires_at: body.expires_at.map(Timestamp::as_millis),
                user,
            },
        )
        .await?;
    let owner = user_name(&app, issued.token.user_id).await;
    let names = role_names(&app, &[&issued.token]).await?;
    Ok(created(&token_out(
        issued.token,
        owner,
        Some(issued.value),
        &names,
    )))
}

/// A token of Posit Connect's form, for the caller only, by a token from a
/// recent `openseat login` (§7).
async fn create_connect(app: &App, caller: &Caller, body: CreateToken) -> ApiResult<Response> {
    if body.user.is_some() {
        return Err(invalid(
            "A token for Posit Connect's clients can only be made for yourself; leave out `user`.",
        ));
    }
    let scopes = parse_asked_scopes(&body.scopes)?;
    let issued = app
        .auth
        .create_connect_token(
            &caller.p,
            NewToken {
                label: body.label,
                scopes,
                expires_at: body.expires_at.map(Timestamp::as_millis),
                user: None,
            },
            |p, now| p.require_recent_sign_in(now),
        )
        .await?;
    let owner = user_name(app, issued.token.user_id).await;
    let names = role_names(app, &[&issued.token]).await?;
    Ok(created(&token_out(
        issued.token,
        owner,
        Some(issued.value),
        &names,
    )))
}

/// One token and what it gives now.
pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let absent = || not_found("token with this id");
    let id: TokenId = id.parse().map_err(|_| absent())?;
    // The case "another account's" is decided by `openseat-auth`, which
    // loads the token.
    let shown = app.auth.show_token(&caller.p, id).await?;
    // The dashboard's token sees another's only as its table allows: with a
    // fresh sign-in.
    if shown.token.user_id != caller.user_id()
        && caller.p.is_dashboard()
        && caller.case(None, "another account's", "").is_err()
    {
        return Err(absent());
    }
    let names = role_names(&app, &[&shown.token]).await?;
    Ok(ok(&TokenShown {
        token: token_out(shown.token, shown.owner, None, &names),
        gives: shown.gives,
    }))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id: TokenId = id.parse().map_err(|_| not_found("token with this id"))?;
    // The case "another account's" of this row is decided by `openseat-auth`,
    // which loads the token and refuses a caller who is no administrator;
    // the route table names it for the list of what the route may do.
    app.auth.revoke_token(&caller.p, id).await?;
    Ok(no_content())
}
