//! Content items (§2): `v1/content` create, read, the `?name=` lookup and
//! the list, and `PATCH` of the title. A content item is a space the
//! extension made, one with an external name and number; spaces made with
//! the Hub's own tools have none and are invisible here (C8).

use crate::error::{CODE_OTHER, ConnectError};
use crate::inner::Caller;
use crate::names;
use crate::router::ServerInfo;
use axum::http::{Method, StatusCode};
use openseat_types::api::spaces::{
    self, CreateSpace, ExternalName, OWNER_ME, RoleFilter, SpaceListQuery, SpaceSummary,
};
use openseat_types::api::{MAX_LIMIT, Page};
use openseat_types::galaxies::OwnerKind;
use openseat_types::id::{SpaceId, SpaceName};
use serde_json::{Map, Value, json};

/// The most content items a list gathers from the Hub, so that one request
/// of a client never becomes an unbounded number of inner ones.
pub const MAX_LISTED: usize = 1000;

/// The most bytes of a request body of these endpoints.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Connect's `app_mode` for a Hub type (C23).
pub fn app_mode(content_type: &str) -> &'static str {
    match content_type {
        "shiny-r" => "shiny",
        "plumber" => "api",
        "shiny-python" => "python-shiny",
        "fastapi" => "python-fastapi",
        "streamlit" => "python-streamlit",
        "quarto" => "quarto-static",
        "rmarkdown" => "rmd-static",
        "static" => "static",
        _ => "unknown",
    }
}

/// The address of the space's page, which Connect's clients show as the
/// dashboard (C21).
pub fn dashboard_url(info: &ServerInfo, id: SpaceId) -> String {
    format!("{}/auth/spaces/{id}", info.hub_origin.trim_end_matches('/'))
}

/// The space's primary address, ending in `/`.
fn content_url(space: &SpaceSummary) -> String {
    if space.url.ends_with('/') {
        space.url.clone()
    } else {
        format!("{}/", space.url)
    }
}

/// When the space last had a version activated, as far as the list shows
/// it: `null` without an active version. The Hub's list has no time of
/// activation; the time of the space's last change stands in for it.
fn last_deployed(space: &SpaceSummary) -> Value {
    match space.active_version {
        Some(_) => json!(space.updated_at.to_string()),
        None => Value::Null,
    }
}

fn created(space: &SpaceSummary) -> Value {
    space
        .created_at
        .map_or(Value::Null, |t| json!(t.to_string()))
}

/// A content item in Connect's form.
pub fn item(space: &SpaceSummary, info: &ServerInfo) -> Value {
    let (name, id) = space
        .external
        .as_ref()
        .map_or((String::new(), 0), |e| (e.name.clone(), e.id));
    json!({
        "guid": space.id.to_string(),
        "id": id.to_string(),
        "name": name,
        "title": space.title,
        "description": "",
        "app_mode": app_mode(&space.content_type),
        "locked": false,
        "locked_message": "",
        "access_type": "acl",
        "owner_guid": space.owner_id.map(|u| u.to_string()).unwrap_or_default(),
        "content_url": content_url(space),
        "dashboard_url": dashboard_url(info, space.id),
        "created_time": created(space),
        "last_deployed_time": last_deployed(space),
        "bundle_id": null,
    })
}

/// An item of the legacy `applications` list, and `applications/{id}`.
pub fn legacy_item(space: &SpaceSummary) -> Value {
    let (name, id) = space
        .external
        .as_ref()
        .map_or((String::new(), 0), |e| (e.name.clone(), e.id));
    // A name of an account, or none: a galaxy is no user of Connect's.
    let owner = match space.owner_kind {
        OwnerKind::User => space.owner.as_str(),
        _ => "",
    };
    json!({
        "id": id,
        "guid": space.id.to_string(),
        "name": name,
        "title": space.title,
        "url": content_url(space),
        "owner_username": owner,
        "app_mode": app_mode(&space.content_type),
        "created_time": created(space),
        "last_deployed_time": last_deployed(space),
        "bundle_id": null,
    })
}

fn unreadable() -> ConnectError {
    ConnectError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        CODE_OTHER,
        "hub.error: The Hub's list of spaces could not be read. Try again.",
    )
}

/// A refusal of the request's body. It never repeats what was sent.
pub fn invalid(text: &str) -> ConnectError {
    ConnectError::new(
        StatusCode::BAD_REQUEST,
        CODE_OTHER,
        format!("request.invalid: {text}"),
    )
}

/// The extension-made spaces of `query`, page by page, at most
/// [`MAX_LISTED`].
pub async fn list_spaces(
    caller: &Caller<'_>,
    mut query: SpaceListQuery,
) -> Result<Vec<SpaceSummary>, ConnectError> {
    query.external = Some(true);
    query.limit = Some(MAX_LIMIT);
    let mut out = Vec::new();
    loop {
        let path = format!("{}{}", spaces::LIST.path, query.to_query());
        let page: Page<SpaceSummary> =
            serde_json::from_value(caller.get(&path).await?).map_err(|_| unreadable())?;
        out.extend(page.items.into_iter().filter(|s| s.external.is_some()));
        match page.next {
            Some(next) if out.len() < MAX_LISTED => query.after = Some(next),
            _ => break,
        }
    }
    out.truncate(MAX_LISTED);
    Ok(out)
}

/// The content item of `guid`: an extension-made space where the caller is
/// the owner or a collaborator. Everything else, a malformed guid included,
/// is the same `404` (C8, C27); a malformed guid makes no inner request.
pub async fn find(caller: &Caller<'_>, guid: &str) -> Result<SpaceSummary, ConnectError> {
    let id: SpaceId = guid.parse().map_err(|_| ConnectError::not_found())?;
    find_id(caller, id).await
}

/// As [`find`], by a parsed id.
pub async fn find_id(caller: &Caller<'_>, id: SpaceId) -> Result<SpaceSummary, ConnectError> {
    let query = SpaceListQuery {
        id: Some(id),
        role: Some(RoleFilter::Collaborator),
        ..SpaceListQuery::default()
    };
    list_spaces(caller, query)
        .await?
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(ConnectError::not_found)
}

/// The caller's own extension-made spaces, of one external name if given.
pub async fn own(
    caller: &Caller<'_>,
    external_name: Option<&str>,
) -> Result<Vec<SpaceSummary>, ConnectError> {
    let query = SpaceListQuery {
        owner: Some(OWNER_ME.to_owned()),
        external_name: external_name.map(str::to_owned),
        ..SpaceListQuery::default()
    };
    let mut found = list_spaces(caller, query).await?;
    // Exactly, whatever the Hub compared.
    if let Some(name) = external_name {
        found.retain(|s| s.external.as_ref().is_some_and(|e| e.name == name));
    }
    Ok(found)
}

/// Refuses a JSON body that holds U+0000 in a text, which neither
/// database stores (C39).
pub fn refuse_nul(body: &[u8]) -> Result<(), ConnectError> {
    if openseat_types::text::json_holds_nul(body) {
        return Err(invalid(
            "The body holds the character U+0000 (NUL) in a text, which the server does not \
             store. Remove it.",
        ));
    }
    Ok(())
}

/// The body of a request as a JSON object.
pub fn object(body: &[u8]) -> Result<Map<String, Value>, ConnectError> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    refuse_nul(body)?;
    match serde_json::from_slice(body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(invalid("The body must be a JSON object.")),
    }
}

/// A title as sent: absent, `null`, or a text. An empty text is no title.
/// `None` when the field is absent; `Some(None)` to have no title.
fn title_of(body: &Map<String, Value>) -> Result<Option<Option<String>>, ConnectError> {
    match body.get("title") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(t)) if t.is_empty() => Ok(Some(None)),
        Some(Value::String(t)) => Ok(Some(Some(t.clone()))),
        Some(_) => Err(invalid("`title` must be a text or null.")),
    }
}

/// `GET /v1/content`, with `?name=` or without: the caller's own
/// extension-made spaces, of that name exactly if given.
pub async fn list(
    caller: &Caller<'_>,
    info: &ServerInfo,
    name: Option<&str>,
) -> Result<Value, ConnectError> {
    if let Some(name) = name
        && !names::external_name_ok(name)
    {
        // No space can have it; the key is still checked, so that a key
        // that is none gets its `401` here as everywhere.
        crate::users::current(caller, false).await?;
        return Ok(json!([]));
    }
    let found = own(caller, name).await?;
    Ok(Value::Array(found.iter().map(|s| item(s, info)).collect()))
}

/// `GET /v1/content/{guid}`.
pub async fn get(
    caller: &Caller<'_>,
    info: &ServerInfo,
    guid: &str,
) -> Result<Value, ConnectError> {
    Ok(item(&find(caller, guid).await?, info))
}

/// Whether a refusal of the Hub is that the space name is taken.
fn name_taken(error: &ConnectError) -> bool {
    error.status == StatusCode::CONFLICT
        && (error.error.starts_with("conflict.name_taken:")
            || error.error.starts_with("conflict.address_taken:"))
}

/// `POST /v1/content` `{name, title?}`: a space without a type, with the
/// name as its external name and a space name made from it (§2, "Names").
pub async fn create(
    caller: &Caller<'_>,
    info: &ServerInfo,
    body: &[u8],
) -> Result<Value, ConnectError> {
    let body = object(body)?;
    let external = match body.get("name") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(name)) => name.clone(),
        Some(_) => return Err(invalid("`name` must be a text.")),
    };
    if !names::external_name_ok(&external) {
        return Err(invalid(
            "A content name has at most 200 characters and no control characters.",
        ));
    }
    let title = title_of(&body)?.flatten();
    let candidates = names::candidates(&external, names::random_suffix);
    for candidate in &candidates {
        let Ok(name) = candidate.parse::<SpaceName>() else {
            continue;
        };
        let request = CreateSpace {
            name,
            content_type: String::new(),
            title: title.clone(),
            visibility: None,
            external: Some(ExternalName {
                name: external.clone(),
            }),
        };
        let body = serde_json::to_value(&request).map_err(|_| unreadable())?;
        match caller
            .send(Method::POST, spaces::CREATE.path, Some(body))
            .await
        {
            Ok(answer) => {
                let id = answer
                    .body
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| id.parse::<SpaceId>().ok())
                    .ok_or_else(unreadable)?;
                return Ok(item(&find_id(caller, id).await?, info));
            }
            Err(error) if name_taken(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Err(ConnectError::new(
        StatusCode::CONFLICT,
        CODE_OTHER,
        format!(
            "conflict.name_taken: Every space name tried for this content ({} of them) is \
             taken. Publish it under another name.",
            candidates.len()
        ),
    ))
}

/// `PATCH /v1/content/{guid}`: only `title` is applied, and only when it
/// differs. `name`, `description` and the runtime fields are ignored and
/// never rename anything (C19).
pub async fn update(
    caller: &Caller<'_>,
    info: &ServerInfo,
    guid: &str,
    body: &[u8],
) -> Result<Value, ConnectError> {
    let id: SpaceId = guid.parse().map_err(|_| ConnectError::not_found())?;
    let body = object(body)?;
    let wanted = title_of(&body)?;
    let mut space = find_id(caller, id).await?;
    if let Some(title) = wanted {
        // A change by someone else in between is read again once.
        for attempt in 0..2 {
            if space.title == title {
                break;
            }
            let path = spaces::space_path(&space.name);
            let sent = caller
                .send_if_match(
                    Method::PATCH,
                    &path,
                    Some(json!({ "title": title })),
                    Some(space.revision),
                )
                .await;
            match sent {
                Ok(_) => break,
                Err(error)
                    if attempt == 0
                        && error.status == StatusCode::CONFLICT
                        && error.error.starts_with("conflict.revision:") =>
                {
                    space = find_id(caller, id).await?;
                }
                Err(error) => return Err(error),
            }
        }
        space = find_id(caller, id).await?;
    }
    Ok(item(&space, info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_modes_follow_the_table() {
        for (t, mode) in [
            ("shiny-r", "shiny"),
            ("plumber", "api"),
            ("shiny-python", "python-shiny"),
            ("fastapi", "python-fastapi"),
            ("streamlit", "python-streamlit"),
            ("quarto", "quarto-static"),
            ("rmarkdown", "rmd-static"),
            ("static", "static"),
            ("", "unknown"),
            ("dash", "unknown"),
        ] {
            assert_eq!(app_mode(t), mode, "{t}");
        }
    }

    /// A space of a galaxy has no account as its owner, and none is named.
    #[test]
    fn connect_shows_no_owner() {
        let id = "0193e9a2-0000-7000-8000-000000000001";
        let info = ServerInfo {
            hub_version: "0.0.0".into(),
            public_spaces: false,
            hub_origin: "https://hub.example.com".into(),
            uploads_per_user: 1,
        };
        let summary = |owner: &str, kind: &str, owner_id: Option<&str>| {
            let space = serde_json::from_value(json!({
                "id": id, "name": "ingest", "type": "fastapi", "kind": "service",
                "owner": owner, "owner_kind": kind, "visibility": "private",
                "url": "https://ingest.example.com/", "state": "serving",
                "active_version": 1, "updated_at": "2026-01-01T00:00:00Z",
                "owner_id": owner_id,
            }))
            .unwrap();
            space
        };
        let space: SpaceSummary = summary("galaxy:analytics", "galaxy", None);
        assert_eq!(item(&space, &info)["owner_guid"], "");
        assert_eq!(legacy_item(&space)["owner_username"], "");
        let space = summary("pub-owner", "user", Some(id));
        assert_eq!(item(&space, &info)["owner_guid"], id);
        assert_eq!(legacy_item(&space)["owner_username"], "pub-owner");
    }

    #[test]
    fn a_body_is_an_object_and_titles_are_texts() {
        assert!(object(b"").unwrap().is_empty());
        assert!(object(b"[1]").is_err());
        assert!(object(b"{").is_err());
        let o = object(br#"{"title": ""}"#).unwrap();
        assert_eq!(title_of(&o).unwrap(), Some(None));
        let o = object(br#"{"title": "My API"}"#).unwrap();
        assert_eq!(title_of(&o).unwrap(), Some(Some("My API".into())));
        let o = object(br#"{"name": ""}"#).unwrap();
        assert_eq!(title_of(&o).unwrap(), None);
        let o = object(br#"{"title": 5}"#).unwrap();
        assert!(title_of(&o).is_err());
    }
}
