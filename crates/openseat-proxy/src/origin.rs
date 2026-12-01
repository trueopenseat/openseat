//! The origin rules for space hosts.
//!
//! A browser attaches a viewer's cookies to requests that a page of
//! another space, or of any other site, sends to this space. So a WebSocket
//! upgrade, and any request with a method other than `GET`, `HEAD` or
//! `OPTIONS`, is refused when it names an origin that is neither the
//! space's own nor one the space lists. A request without an `Origin`
//! header does not come from a page of another origin and is let through.

use crate::resolve::{host_port, normalize_host};
use http::header::ORIGIN;
use http::{HeaderMap, Method};

/// Whether the rule applies to a request with this method at all.
pub fn is_checked(method: &Method, websocket: bool) -> bool {
    websocket || !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// An origin in the one form it is compared in: `scheme://host` in lower
/// case, with the port only when it is not the scheme's own. `None` for
/// anything that is not an `http` or `https` origin, including `null`.
pub fn canonical(origin: &str) -> Option<String> {
    let (scheme, rest) = origin.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    // An origin has no path, query or user part. One trailing slash is
    // what people write in a settings file; a browser never sends it.
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.contains(['/', '?', '#', '@', '\\']) {
        return None;
    }
    let host = normalize_host(rest)?;
    let has_port = match rest.strip_prefix('[') {
        Some(literal) => literal
            .split_once(']')
            .is_some_and(|(_, after)| !after.is_empty()),
        None => rest.contains(':'),
    };
    let port = if has_port {
        Some(host_port(rest)?)
    } else {
        None
    };
    Some(match port {
        Some(port) if port != default_port => format!("{scheme}://{host}:{port}"),
        _ => format!("{scheme}://{host}"),
    })
}

/// The origin of a space as the browser sees it: the scheme the client
/// used and the host it asked for.
pub fn own(https: bool, host: &str) -> Option<String> {
    let scheme = if https { "https" } else { "http" };
    canonical(&format!("{scheme}://{host}"))
}

/// Whether a request that the rule applies to may pass: it has no
/// `Origin`, or exactly one that is the space's own or a listed one.
pub fn is_allowed(headers: &HeaderMap, own_origin: Option<&str>, allowed: &[String]) -> bool {
    let mut values = headers.get_all(ORIGIN).iter();
    let Some(value) = values.next() else {
        return true;
    };
    if values.next().is_some() {
        return false;
    }
    let Some(origin) = value.to_str().ok().and_then(canonical) else {
        return false;
    };
    own_origin == Some(origin.as_str())
        || allowed
            .iter()
            .any(|listed| canonical(listed).as_deref() == Some(origin.as_str()))
}
