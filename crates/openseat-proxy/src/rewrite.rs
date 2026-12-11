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
use openseat_types::api::tokens::is_connect_token_shape;
use openseat_types::id::SpaceId;
use openseat_types::ports::{SignPurpose, Signer, Viewer};

/// The names of the Hub's cookies without the `__Host-` prefix.
const COOKIE_BASES: [&str; 5] = [
    "openseat_elsewhere",
    "openseat_session",
    "openseat_content",
    "openseat_route",
    "openseat_state",
];

pub const USER: HeaderName = HeaderName::from_static("x-openseat-user");
pub const GROUPS: HeaderName = HeaderName::from_static("x-openseat-groups");
pub const IDENTITY: HeaderName = HeaderName::from_static("x-openseat-identity");
/// The header in which Posit Connect names the viewer to an application
/// written for it, added with `[compat] connect_identity` (stage 3b §6).
pub const CONNECT_CREDENTIALS: HeaderName = HeaderName::from_static("rstudio-connect-credentials");
/// The header in which Shiny for R reads `session$user` and
/// `session$groups`, as Posit Connect sends it beside
/// [`CONNECT_CREDENTIALS`], with the same value.
pub const SHINY_CREDENTIALS: HeaderName = HeaderName::from_static("shiny-server-credentials");
pub const REQUEST_ID: HeaderName = HeaderName::from_static("x-openseat-request-id");
/// The header in which a caller may send its Hub token to a space instead
/// of `Authorization`, so that `Authorization` stays the application's. It
/// is read by the proxy and never passed on (it begins with `x-openseat-`).
pub const ALT_AUTH: HeaderName = HeaderName::from_static("x-openseat-auth");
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

/// The pieces of an `Authorization` value: split on ASCII whitespace and
/// commas, so that neither a tab after the scheme nor a list of
/// credentials hides one, and on the marks that surround a parameter's
/// value (`token="…"`, `a=b;c`, `user:password`). The Hub's credentials are
/// ASCII, so the value is split as bytes and a piece that is not text is no
/// credential of the Hub's; the bytes around it cannot hide one.
fn pieces(value: &[u8]) -> impl Iterator<Item = &str> {
    value
        .split(|b| {
            !b.is_ascii()
                || b.is_ascii_whitespace()
                || matches!(b, b',' | b'"' | b'=' | b';' | b':')
        })
        .filter(|piece| !piece.is_empty())
        .filter_map(|piece| std::str::from_utf8(piece).ok())
}

/// Whether an `Authorization` value holds a Hub credential: a piece that
/// begins with `ost_` or `osc_`, under any scheme or none (C31).
pub fn has_hub_credential(value: &[u8]) -> bool {
    pieces(value)
        .any(|piece| piece.starts_with(TOKEN_PREFIX) || piece.starts_with(CHANGE_TOKEN_PREFIX))
}

/// The pieces of an `Authorization` value that have the shape of a token of
/// Posit Connect's form, 32 letters and digits (§6).
pub fn connect_shaped(value: &[u8]) -> impl Iterator<Item = &str> {
    pieces(value).filter(|piece| is_connect_token_shape(piece))
}

/// Whether an `Authorization` value holds, or looks like, a Hub token: a
/// Hub credential, or a piece of the shape of a Connect key, under any
/// scheme or none. A 32-letter-and-digit credential of the application's
/// own under `Basic` or `Bearer` is therefore removed too; a Connect key
/// reaching application code would be worse. A space can say otherwise
/// with `X-OpenSeat-Auth` or `[session] pass_authorization`.
fn is_hub_token(value: &[u8]) -> bool {
    has_hub_credential(value) || connect_shaped(value).next().is_some()
}

/// What `X-OpenSeat-Auth` holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AltAuth<'a> {
    /// No such header.
    Absent,
    /// More than one, or a value that is neither `Bearer <token>` nor a
    /// bare token.
    Malformed,
    /// The token: `Bearer <token>` or the bare value.
    Token(&'a str),
}

/// Reads `X-OpenSeat-Auth`, whose name is compared without case.
pub fn alt_auth(headers: &HeaderMap) -> AltAuth<'_> {
    let mut values = headers.get_all(ALT_AUTH).iter();
    let Some(value) = values.next() else {
        return AltAuth::Absent;
    };
    if values.next().is_some() {
        return AltAuth::Malformed;
    }
    let Ok(text) = value.to_str() else {
        return AltAuth::Malformed;
    };
    let text = text.trim();
    let token = match text.split_once(|c: char| c.is_ascii_whitespace()) {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bearer") => rest.trim(),
        Some(_) => return AltAuth::Malformed,
        None => text,
    };
    if token.is_empty()
        || token.eq_ignore_ascii_case("bearer")
        || token.contains(|c: char| c.is_ascii_whitespace())
    {
        return AltAuth::Malformed;
    }
    AltAuth::Token(token)
}

/// Which `Authorization` headers reach the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthorizationRule {
    /// All of them are removed when any holds a Hub credential or a piece
    /// of a Connect key's shape (C31, §6).
    Hub,
    /// The caller said `Authorization` is the application's, with a valid
    /// `X-OpenSeat-Auth`, or the space passes it (`pass_authorization`)
    /// and no piece is a Connect key the Hub knows: all of them are removed
    /// only when any holds a Hub credential.
    Application,
    /// All of them are removed: under `pass_authorization`, one holds a
    /// Connect key the Hub knows, or that could not be known.
    Remove,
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
    /// Whether the identity headers `X-OpenSeat-User` and
    /// `X-OpenSeat-Groups` are added (`identity = "header"`).
    pub identity_headers: bool,
    /// Whether the identity token `X-OpenSeat-Identity` is added: with
    /// either `identity`, since an instance started for one user also
    /// presents it on its Hub socket (stage 2b §5).
    pub identity_token: bool,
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
    /// Which `Authorization` headers are passed on.
    pub authorization: AuthorizationRule,
    /// Whether `RStudio-Connect-Credentials` and `Shiny-Server-Credentials`
    /// are added for a signed-in viewer (`[compat] connect_identity`), where
    /// the identity headers are (`identity_headers`).
    pub connect_identity: bool,
}

/// The value of `RStudio-Connect-Credentials`: the viewer's name and
/// groups as Connect gives them, `{"user": …, "groups": […]}`. Characters
/// beyond ASCII are written as JSON escapes, so that the value is a valid
/// header and decodes to the same names.
pub fn connect_credentials(viewer: &Viewer) -> String {
    let value = serde_json::json!({ "user": viewer.name, "groups": viewer.groups });
    let mut out = String::new();
    for c in value.to_string().chars() {
        if c.is_ascii() && !c.is_ascii_control() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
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
    // application's own business. `X-OpenSeat-Auth` went with the
    // `x-openseat-` headers above.
    let hub_owned = |value: &HeaderValue| match out.authorization {
        AuthorizationRule::Hub => is_hub_token(value.as_bytes()),
        AuthorizationRule::Application => has_hub_credential(value.as_bytes()),
        AuthorizationRule::Remove => true,
    };
    if headers.get_all(AUTHORIZATION).iter().any(hub_owned) {
        headers.remove(AUTHORIZATION);
    }

    if let (Some(viewer), true) = (out.viewer, out.identity_headers) {
        let groups: Vec<String> = viewer
            .groups
            .iter()
            .map(|group| header_text(group, b","))
            .collect();
        for (name, value) in [
            (USER, header_text(&viewer.name, b"")),
            (GROUPS, groups.join(",")),
        ] {
            if let Ok(value) = HeaderValue::from_str(&value) {
                headers.insert(name, value);
            }
        }
    }
    // Connect's form of the same identity, under the same rule for which
    // viewers are named to the application.
    if let (Some(viewer), true, true) = (out.viewer, out.identity_headers, out.connect_identity)
        && let Ok(value) = HeaderValue::from_str(&connect_credentials(viewer))
    {
        headers.insert(SHINY_CREDENTIALS, value.clone());
        headers.insert(CONNECT_CREDENTIALS, value);
    }
    if let (Some(viewer), true) = (out.viewer, out.identity_token) {
        let token = identity_token(out.signer, viewer, out.space_id, out.now_s);
        if let Ok(value) = HeaderValue::from_str(&token) {
            headers.insert(IDENTITY, value);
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

/// Whether a `Set-Cookie` value names its cookie with the `__Host-` prefix.
/// Browsers compare the prefix without regard to case.
fn is_host_prefixed(value: &[u8]) -> bool {
    let pair = value.split(|&b| b == b';').next().unwrap_or_default();
    let name = pair.split(|&b| b == b'=').next().unwrap_or(pair);
    name.trim_ascii()
        .get(..7)
        .is_some_and(|start| start.eq_ignore_ascii_case(b"__Host-"))
}

/// What is done to an instance's answer where spaces share a host, as the
/// core specification has it for its `host` mode: cookies are limited to
/// the space's path, and `Service-Worker-Allowed` is removed so that a
/// space cannot register a worker over other paths of the host.
/// `Clear-Site-Data` is removed too: it would clear the cookies and the
/// storage of the whole host, which are other spaces' and the Hub's.
///
/// A cookie with the `__Host-` prefix cannot be kept: a browser takes one
/// only with `Path=/`, which is the whole host, and refuses it with the
/// space's path. It is left out, and the answer is `true` so that the
/// caller can say so in the log.
///
/// Call it before [`response_headers`].
pub fn confine_to_prefix(headers: &mut HeaderMap, base: &str) -> bool {
    headers.remove("service-worker-allowed");
    headers.remove("clear-site-data");
    let mut dropped = false;
    let cookies: Vec<HeaderValue> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter(|value| {
            let host_prefixed = is_host_prefixed(value.as_bytes());
            dropped |= host_prefixed;
            !host_prefixed
        })
        .filter_map(|value| {
            HeaderValue::from_bytes(&confine_set_cookie(value.as_bytes(), base)).ok()
        })
        .collect();
    headers.remove(SET_COOKIE);
    for cookie in cookies {
        headers.append(SET_COOKIE, cookie);
    }
    dropped
}

/// The prefixes that matter when an answer names a path on the same host.
#[derive(Clone, Copy, Debug)]
pub struct Prefixes<'a> {
    /// The prefix the request came in under, such as `/shop` or
    /// `/s/sales`. Never empty.
    pub used: &'a str,
    /// The prefix of the address made from the space's name, `/s/<name>`.
    /// A path under it is a path of the same space; where the request came
    /// in under an alias it is written with the alias instead.
    pub own: &'a str,
    /// Whether the proxy removed the prefix from the request, so that a
    /// path the application wrote is a path inside the space.
    pub stripped: bool,
}

impl Prefixes<'_> {
    /// The path as the browser must be given it, or `None` where the value
    /// is left as it is: a full address, a value relative to the page, one
    /// with two leading slashes (another host), or a path already under
    /// the prefix in use.
    fn target(&self, value: &[u8]) -> Option<Vec<u8>> {
        let under = |prefix: &str| {
            value
                .strip_prefix(prefix.as_bytes())
                .filter(|rest| rest.is_empty() || matches!(rest[0], b'/' | b'?' | b'#'))
        };
        let is_path = value.first() == Some(&b'/') && value.get(1) != Some(&b'/');
        if !is_path || self.used.is_empty() || under(self.used).is_some() {
            return None;
        }
        let mut out = self.used.as_bytes().to_vec();
        if let Some(rest) = under(self.own).filter(|_| !self.own.is_empty()) {
            // The space's other address: the same place, under the address
            // in use. Without this an alias would answer
            // `/shop/s/sales/login`.
            out.extend_from_slice(rest);
        } else if self.stripped {
            out.extend_from_slice(value);
        } else {
            return None;
        }
        Some(out)
    }

    /// The value of a `Refresh` header: `5; url=/next`, where `url=` and
    /// quotes around the address may be missing.
    fn refresh(&self, value: &[u8]) -> Option<Vec<u8>> {
        let after = value.iter().position(|&b| b == b';' || b == b',')? + 1;
        let blank = |at: usize| {
            at + value[at..]
                .iter()
                .take_while(|b| b.is_ascii_whitespace())
                .count()
        };
        let mut start = blank(after);
        if value
            .get(start..start + 3)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"url"))
        {
            let equals = blank(start + 3);
            if value.get(equals) == Some(&b'=') {
                start = blank(equals + 1);
            }
        }
        let mut end = value.len();
        if let Some(quote @ (b'"' | b'\'')) = value.get(start).copied() {
            start += 1;
            end = start + value[start..].iter().position(|&b| b == quote)?;
        }
        let target = self.target(&value[start..end])?;
        Some([&value[..start], &target, &value[end..]].concat())
    }

    /// The value of a `Link` header: each target between `<` and `>`.
    fn link(&self, value: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(value.len());
        let mut changed = false;
        let mut quoted = false;
        let mut at = 0;
        while at < value.len() {
            let byte = value[at];
            out.push(byte);
            at += 1;
            match byte {
                b'"' => quoted = !quoted,
                b'<' if !quoted => {
                    let Some(len) = value[at..].iter().position(|&b| b == b'>') else {
                        continue;
                    };
                    let inside = &value[at..at + len];
                    match self.target(inside) {
                        Some(target) => {
                            changed = true;
                            out.extend_from_slice(&target);
                        }
                        None => out.extend_from_slice(inside),
                    }
                    at += len;
                }
                _ => {}
            }
        }
        changed.then_some(out)
    }
}

/// Gives the paths on the same host that an answer names the prefix the
/// browser knows the space under. An application that was asked for
/// `/report` and redirects to `/login` means `<prefix>/login`: it never
/// saw the prefix. The headers looked at are every `Location` and
/// `Content-Location`, the address in `Refresh`, and the targets of
/// `Link`. Nothing in a body is changed.
pub fn prefix_targets(headers: &mut HeaderMap, prefixes: Prefixes<'_>) {
    type Rewrite = for<'a> fn(&Prefixes<'a>, &[u8]) -> Option<Vec<u8>>;
    let each: [(HeaderName, Rewrite); 4] = [
        (header::LOCATION, |p, v| p.target(v)),
        (header::CONTENT_LOCATION, |p, v| p.target(v)),
        (header::REFRESH, |p, v| p.refresh(v)),
        (header::LINK, |p, v| p.link(v)),
    ];
    for (name, rewrite) in each {
        let values: Vec<HeaderValue> = headers.get_all(&name).iter().cloned().collect();
        let mut changed = false;
        let rewritten: Vec<HeaderValue> = values
            .into_iter()
            .map(|value| {
                match rewrite(&prefixes, value.as_bytes())
                    .and_then(|new| HeaderValue::from_bytes(&new).ok())
                {
                    Some(new) => {
                        changed = true;
                        new
                    }
                    None => value,
                }
            })
            .collect();
        if changed {
            headers.remove(&name);
            for value in rewritten {
                headers.append(&name, value);
            }
        }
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

/// Whether a `Set-Cookie` value sets the cookie `name`, with or without a
/// `__Host-` or `__Secure-` prefix; compared as a browser does, with case.
fn sets_cookie_named(value: &[u8], name: Option<&str>) -> bool {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return false;
    };
    let pair = value.split(|&b| b == b';').next().unwrap_or(value);
    let set = pair
        .split(|&b| b == b'=')
        .next()
        .unwrap_or(pair)
        .trim_ascii();
    let set = String::from_utf8_lossy(set);
    let set = set
        .strip_prefix("__Host-")
        .or_else(|| set.strip_prefix("__Secure-"))
        .unwrap_or(&set);
    set == name
}

/// Turns the headers an instance answered with into the headers the
/// client receives. `set_cookies` are the Hub's own cookies to add.
///
/// `balancer` is the name of the cookie the balancer routes by
/// (`cluster.balancer_cookie`): an application's `Set-Cookie` of that
/// name never reaches the client, with a `Domain` or without (C110).
pub fn response_headers(
    headers: &mut HeaderMap,
    request_id: &str,
    set_cookies: &[String],
    websocket: bool,
    balancer: Option<&str>,
) {
    strip_hop_by_hop(headers);
    remove_where(headers, |name| name.starts_with("x-openseat-"));

    let cookies: Vec<HeaderValue> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter(|value| !sets_cookie_named(value.as_bytes(), balancer))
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
