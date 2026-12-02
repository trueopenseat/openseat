//! Header and cookie removal and addition: the identity boundary.
//!
//! An application must never see a credential for the Hub, and a client
//! must never be able to tell an application who the viewer is. So on the
//! way in, every Hub cookie, every Hub token and every header that could
//! pass for the Hub's word is removed, and then the Hub adds its own. On
//! the way out, an application cannot set or replace a Hub cookie, cannot
//! set a cookie for the whole content domain, and cannot speak in the
//! Hub's `X-OpenSeat-` headers.

use crate::forward::Forwarded;
use http::header::{
    AUTHORIZATION, CONNECTION, COOKIE, HeaderName, HeaderValue, SET_COOKIE, UPGRADE,
};
use http::{HeaderMap, header};
use openseat_types::api::auth::{CHANGE_TOKEN_PREFIX, TOKEN_PREFIX};
use openseat_types::id::SpaceId;
use openseat_types::ports::{SignPurpose, Signer, Viewer};

/// The names of the Hub's cookies without the `__Host-` prefix.
const COOKIE_BASES: [&str; 4] = [
    "openseat_session",
    "openseat_content",
    "openseat_route",
    "openseat_state",
];

pub const USER: HeaderName = HeaderName::from_static("x-openseat-user");
pub const GROUPS: HeaderName = HeaderName::from_static("x-openseat-groups");
pub const IDENTITY: HeaderName = HeaderName::from_static("x-openseat-identity");
pub const REQUEST_ID: HeaderName = HeaderName::from_static("x-openseat-request-id");
pub const FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
pub const FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
pub const FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
pub const FORWARDED_PREFIX: HeaderName = HeaderName::from_static("x-forwarded-prefix");

/// Headers that belong to one connection and are never passed on.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Header name prefixes with which a client could forge identity: the
/// Hub's own, and those of Posit Connect that applications written for it
/// read.
const IDENTITY_PREFIXES: [&str; 4] = [
    "x-openseat-",
    "rstudio-connect-",
    "posit-connect-",
    "shiny-server-",
];

/// Headers about the client that only the Hub may state.
const CLIENT_HEADERS: [&str; 7] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "x-forwarded-prefix",
    "x-forwarded-port",
    "x-real-ip",
];

/// Whether a cookie name is one of the Hub's, with or without a prefix.
/// Compared without case: a name that differs only in case is not the
/// Hub's cookie, but nothing honest uses one either.
pub fn is_hub_cookie(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    let base = name
        .strip_prefix("__host-")
        .or_else(|| name.strip_prefix("__secure-"))
        .unwrap_or(&name);
    // In `host` mode the routing cookie is named after its space:
    // `openseat_route_<space id>`.
    COOKIE_BASES.contains(&base) || base.starts_with("openseat_route_")
}

/// The `Cookie` value an instance receives: what the client sent without
/// the Hub's cookies. `None` when nothing is left.
pub fn strip_hub_cookies<'a>(values: impl Iterator<Item = &'a [u8]>) -> Option<Vec<u8>> {
    let mut kept: Vec<u8> = Vec::new();
    for value in values {
        for pair in value.split(|&b| b == b';') {
            let pair = pair.trim_ascii();
            if pair.is_empty() {
                continue;
            }
            let name = pair.split(|&b| b == b'=').next().unwrap_or(pair);
            if is_hub_cookie(&String::from_utf8_lossy(name)) {
                continue;
            }
            if !kept.is_empty() {
                kept.extend_from_slice(b"; ");
            }
            kept.extend_from_slice(pair);
        }
    }
    (!kept.is_empty()).then_some(kept)
}

/// Whether an `Authorization` value holds, or looks like, a Hub token.
fn is_hub_token(value: &[u8]) -> bool {
    bearer(value).is_some_and(|token| {
        token.starts_with(TOKEN_PREFIX) || token.starts_with(CHANGE_TOKEN_PREFIX)
    })
}

/// The token of an `Authorization: Bearer` value.
pub fn bearer(value: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(value).ok()?.trim();
    let (scheme, token) = text.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Removes the hop-by-hop headers, including those the `Connection` header
/// names.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|token| HeaderName::from_bytes(token.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
}

fn remove_where(headers: &mut HeaderMap, matches: impl Fn(&str) -> bool) {
    let names: Vec<HeaderName> = headers
        .keys()
        .filter(|name| matches(name.as_str()))
        .cloned()
        .collect();
    for name in names {
        headers.remove(name);
    }
}

/// A text as a header value: printable ASCII as it is, every other byte
/// and `%` percent-encoded, so that no name can break the header or be
/// read in two ways. `also` names further characters to encode.
fn header_text(text: &str, also: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if (0x20..0x7f).contains(&byte) && byte != b'%' && !also.contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The identity token: a value signed by the Hub that names the viewer,
/// their groups, the space and the content session. It is not a
/// credential for the Hub's API.
pub fn identity_token(
    signer: &dyn Signer,
    viewer: &Viewer,
    space_id: SpaceId,
    issued_at_s: u64,
) -> String {
    let claims = serde_json::json!({
        "v": 1,
        "user_id": viewer.user_id,
        "user": viewer.name,
        "groups": viewer.groups,
        "space_id": space_id,
        "content_session": viewer.content_session(),
        "iat": issued_at_s,
    });
    signer.sign(SignPurpose::Identity, claims.to_string().as_bytes())
}

/// What the Hub says about one request to an instance.
pub struct Outgoing<'a> {
    /// The signed-in viewer; `None` for an anonymous visitor of a public
    /// space.
    pub viewer: Option<&'a Viewer>,
    /// Whether the identity headers are added (`identity = "header"`).
    pub identity_headers: bool,
    pub space_id: SpaceId,
    pub signer: &'a dyn Signer,
    pub forwarded: &'a Forwarded,
    /// The path prefix the proxy removed from the request's path, such as
    /// `/s/sales`; empty for a space at the root of a host. It is sent as
    /// `X-Forwarded-Prefix`.
    pub prefix: &'a str,
    pub request_id: &'a str,
    /// A WebSocket upgrade: the upgrade headers are put back.
    pub websocket: bool,
    /// Seconds since the Unix epoch, for the identity token.
    pub now_s: u64,
}

/// Turns the headers a client sent into the headers an instance receives.
pub fn request_headers(headers: &mut HeaderMap, out: &Outgoing<'_>) {
    strip_hop_by_hop(headers);
    remove_where(headers, |name| {
        // Many servers and frameworks read `_` and `-` in a header name as
        // the same character (CGI and WSGI turn both into `_`), so
        // `X_OpenSeat_User` would pass for the Hub's header. No name with
        // an underscore is passed on, as nginx does by default; standard
        // headers have none.
        name.contains('_')
            || IDENTITY_PREFIXES.iter().any(|p| name.starts_with(p))
            || CLIENT_HEADERS.contains(&name)
    });

    // The Hub's cookies never reach application code.
    let cookies = strip_hub_cookies(headers.get_all(COOKIE).iter().map(HeaderValue::as_bytes));
    headers.remove(COOKIE);
    if let Some(value) = cookies.and_then(|c| HeaderValue::from_bytes(&c).ok()) {
        headers.insert(COOKIE, value);
    }

    // Neither does a Hub token. Any other `Authorization` is the
    // application's own business.
    if headers
        .get_all(AUTHORIZATION)
        .iter()
        .any(|value| is_hub_token(value.as_bytes()))
    {
        headers.remove(AUTHORIZATION);
    }

    if let (Some(viewer), true) = (out.viewer, out.identity_headers) {
        let groups: Vec<String> = viewer
            .groups
            .iter()
            .map(|group| header_text(group, b","))
            .collect();
        let token = identity_token(out.signer, viewer, out.space_id, out.now_s);
        for (name, value) in [
            (USER, header_text(&viewer.name, b"")),
            (GROUPS, groups.join(",")),
            (IDENTITY, token),
        ] {
            if let Ok(value) = HeaderValue::from_str(&value) {
                headers.insert(name, value);
            }
        }
    }

    let forwarded = out.forwarded;
    let proto = if forwarded.https { "https" } else { "http" };
    for (name, value) in [
        (FORWARDED_FOR, forwarded.chain.as_str()),
        (FORWARDED_PROTO, proto),
        (FORWARDED_HOST, forwarded.host.as_str()),
        (REQUEST_ID, out.request_id),
    ] {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    }

    if !out.prefix.is_empty()
        && let Ok(value) = HeaderValue::from_str(out.prefix)
    {
        headers.insert(FORWARDED_PREFIX, value);
    }

    if out.websocket {
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    }
}

/// A `Set-Cookie` value of an application limited to the space's path
/// prefix `base`, such as `/s/sales`. A `Path` inside the prefix is kept.
/// Any other absolute path is what the application sees of its own
/// address, so the prefix is put in front of it. A cookie without a
/// `Path` is left alone: the browser limits it to the directory of the
/// request's path, which is inside the prefix.
pub fn confine_set_cookie(value: &[u8], base: &str) -> Vec<u8> {
    let mut parts = value.split(|&b| b == b';');
    let mut out = parts.next().unwrap_or_default().to_vec();
    for attribute in parts {
        let mut halves = attribute.splitn(2, |&b| b == b'=');
        let key = halves.next().unwrap_or_default().trim_ascii();
        out.push(b';');
        if !key.eq_ignore_ascii_case(b"path") {
            out.extend_from_slice(attribute);
            continue;
        }
        let path = halves.next().unwrap_or_default().trim_ascii();
        let inside = path
            .strip_prefix(base.as_bytes())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"));
        out.extend_from_slice(b" Path=");
        if inside {
            out.extend_from_slice(path);
        } else {
            out.extend_from_slice(base.as_bytes());
            if path.starts_with(b"/") {
                out.extend_from_slice(path);
            } else {
                out.push(b'/');
            }
        }
    }
    out
}

/// What is done to an instance's answer where spaces share a host, as the
/// core specification has it for its `host` mode: cookies are limited to
/// the space's path, and `Service-Worker-Allowed` is removed so that a
/// space cannot register a worker over other paths of the host. Call it
/// before [`response_headers`].
pub fn confine_to_prefix(headers: &mut HeaderMap, base: &str) {
    headers.remove("service-worker-allowed");
    let cookies: Vec<HeaderValue> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| {
            HeaderValue::from_bytes(&confine_set_cookie(value.as_bytes(), base)).ok()
        })
        .collect();
    headers.remove(SET_COOKIE);
    for cookie in cookies {
        headers.append(SET_COOKIE, cookie);
    }
}

/// Gives a `Location` that is a path on the same host the prefix the proxy
/// removed from the request. An application that was asked for `/report`
/// and redirects to `/login` means `<prefix>/login`: it never saw the
/// prefix. A location that is a full address, one relative to the page,
/// one with two leading slashes (another host), or one already under the
/// prefix is left as it is.
pub fn prefix_location(headers: &mut HeaderMap, base: &str) {
    let Some(location) = headers.get(http::header::LOCATION) else {
        return;
    };
    let value = location.as_bytes();
    let is_path = value.first() == Some(&b'/') && value.get(1) != Some(&b'/');
    let under = value
        .strip_prefix(base.as_bytes())
        .is_some_and(|rest| rest.is_empty() || matches!(rest[0], b'/' | b'?' | b'#'));
    if !is_path || under || base.is_empty() {
        return;
    }
    let mut prefixed = base.as_bytes().to_vec();
    prefixed.extend_from_slice(value);
    if let Ok(value) = HeaderValue::from_bytes(&prefixed) {
        headers.insert(http::header::LOCATION, value);
    }
}

/// A `Set-Cookie` value of an application as the browser receives it:
/// without a `Domain` attribute, so that the cookie stays on the space's
/// own host. `None` for a cookie with one of the Hub's names.
pub fn rewrite_set_cookie(value: &[u8]) -> Option<Vec<u8>> {
    let mut parts = value.split(|&b| b == b';');
    let pair = parts.next()?;
    let name = pair.split(|&b| b == b'=').next().unwrap_or(pair);
    if is_hub_cookie(&String::from_utf8_lossy(name)) {
        return None;
    }
    let mut out = pair.to_vec();
    for attribute in parts {
        let key = attribute.split(|&b| b == b'=').next().unwrap_or(attribute);
        if key.trim_ascii().eq_ignore_ascii_case(b"domain") {
            continue;
        }
        out.push(b';');
        out.extend_from_slice(attribute);
    }
    Some(out)
}

/// Turns the headers an instance answered with into the headers the
/// client receives. `set_cookies` are the Hub's own cookies to add.
pub fn response_headers(
    headers: &mut HeaderMap,
    request_id: &str,
    set_cookies: &[String],
    websocket: bool,
) {
    strip_hop_by_hop(headers);
    remove_where(headers, |name| name.starts_with("x-openseat-"));

    let cookies: Vec<HeaderValue> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| rewrite_set_cookie(value.as_bytes()))
        .filter_map(|value| HeaderValue::from_bytes(&value).ok())
        .collect();
    headers.remove(SET_COOKIE);
    for cookie in cookies {
        headers.append(SET_COOKIE, cookie);
    }
    for cookie in set_cookies {
        if let Ok(value) = HeaderValue::from_str(cookie) {
            headers.append(SET_COOKIE, value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert(REQUEST_ID, value);
    }
    if websocket {
        headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    }
}
