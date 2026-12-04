//! The content check (§2, C21): `GET /content/{guid}/` and every path
//! below it, on the Hub host. Python's client asks it after an
//! application's task, with the key; Publisher after every deployment.
//!
//! The request is never forwarded to an instance and never redirected with
//! the key, so the key does not leave the Hub host. Without any key (a
//! person following an old link) the answer is a redirect to the space's
//! page for every well-formed guid, made without a lookup, so that it says
//! nothing about the space.

use crate::auth;
use crate::content;
use crate::error::ConnectError;
use crate::inner::Caller;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use openseat_types::id::SpaceId;

/// Where the check answers on the Hub host.
pub const PREFIX: &str = "/content";

/// The guid of a path under [`PREFIX`], as written. `None` for a path
/// outside it.
pub fn guid_of(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(PREFIX)?.strip_prefix('/')?;
    Some(rest.split('/').next().unwrap_or_default())
}

/// Whether the request carries anything that could be a key.
fn has_credential(headers: &HeaderMap) -> bool {
    headers.contains_key(header::AUTHORIZATION) || auth::check_x_auth_token(headers).is_err()
}

fn text(status: StatusCode, body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// The redirect of a request without a key: to the space's page, which
/// applies the person's sign-in and the uniform not-found.
fn to_page(id: SpaceId) -> Response {
    let location = format!("/auth/spaces/{id}");
    let mut response = text(StatusCode::FOUND, format!("See {location}\n"));
    if let Ok(value) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

/// The check, without its inner requests: what the answer is for a guid
/// before any lookup. `Ok(id)` means: look the space up with the key.
pub fn before_lookup(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Result<Result<SpaceId, Response>, ConnectError> {
    if !(*method == Method::GET || *method == Method::HEAD) {
        return Err(ConnectError::not_found());
    }
    let id: SpaceId = guid_of(path)
        .and_then(|g| g.parse().ok())
        .ok_or_else(ConnectError::not_found)?;
    if !has_credential(headers) {
        return Ok(Err(to_page(id)));
    }
    Ok(Ok(id))
}

/// With the key: `200` with a short text naming the space's address when it
/// has an active version, the not-found form otherwise.
pub async fn with_key(caller: &Caller<'_>, id: SpaceId) -> Result<Response, ConnectError> {
    let space = content::find_id(caller, id).await?;
    if space.active_version.is_none() {
        return Err(ConnectError::not_found());
    }
    Ok(text(
        StatusCode::OK,
        format!(
            "The content of space `{}` is served at {}\n",
            space.name, space.url
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_key_every_well_formed_guid_is_sent_to_its_page() {
        let guid = "0193a5b0-0000-7000-8000-000000000010";
        let none = HeaderMap::new();
        for path in [
            format!("/content/{guid}"),
            format!("/content/{guid}/"),
            format!("/content/{guid}/_bundle2/x"),
        ] {
            let Ok(Err(response)) = before_lookup(&Method::GET, &path, &none) else {
                panic!("{path}");
            };
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/auth/spaces/{guid}").as_str()
            );
        }
        // A malformed guid is the not-found form, with a key or without.
        let mut keyed = HeaderMap::new();
        keyed.insert(header::AUTHORIZATION, "Key abc".parse().unwrap());
        for headers in [&none, &keyed] {
            for path in [
                "/content/",
                "/content/x/",
                "/content/0193A5B0-0000-7000-8000-000000000010/",
            ] {
                let err = before_lookup(&Method::GET, path, headers).unwrap_err();
                assert_eq!(err.status, StatusCode::NOT_FOUND, "{path}");
            }
        }
        let Ok(Ok(id)) = before_lookup(&Method::GET, &format!("/content/{guid}/"), &keyed) else {
            panic!("a key leads to a lookup");
        };
        assert_eq!(id.to_string(), guid);
        assert!(before_lookup(&Method::POST, &format!("/content/{guid}/"), &none).is_err());
    }
}
