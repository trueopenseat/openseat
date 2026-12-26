//! Which space a host name means, and how the hub looks a space up.

use openseat_types::id::{AddressId, SpaceId, SpaceName};
use openseat_types::plan::SlotUnit;
use openseat_types::ports::PortFuture;
use openseat_types::settings::Identity;
use std::time::Duration;

/// What the proxy needs to know about a space to serve a request for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceRoute {
    pub space_id: SpaceId,
    /// The address the request came in on.
    pub address_id: AddressId,
    /// Whether that address is an alias, and not the one made from the
    /// space's name. In `host` mode the two are served under different
    /// paths.
    pub alias: bool,
    /// Whether that address is a custom domain: a host of its own, served
    /// at its root, in every content mode.
    pub domain: bool,
    /// Whether the space has a custom domain attached, whether or not it
    /// can be served. In `host` mode such a space is not served on the
    /// content host at all.
    pub has_domain: bool,
    /// The origins of the space's addresses that can be served. A request
    /// from a page of one of them is from the space itself.
    pub own_origins: Vec<String>,
    /// The space's own name, for the `openseat.space` attribute and the
    /// pages. A request may have arrived under another name of the space.
    pub name: SpaceName,
    /// Whether a path prefix is removed before the request is forwarded:
    /// true unless the content type's plan says otherwise.
    pub strip_prefix: bool,
    /// A request header in which the proxy passes the path prefix to the
    /// application, if the content type's plan names one.
    pub base_path_header: Option<String>,
    pub slot_unit: SlotUnit,
    /// With `Header`, the identity headers are added to each request.
    pub identity: Identity,
    /// The limit on one proxied request. It does not apply to WebSockets.
    pub request_timeout: Duration,
    /// Further origins the space accepts state-changing requests and
    /// WebSocket upgrades from, such as `https://tools.example.com`.
    pub allowed_origins: Vec<String>,
    /// `[session] pass_authorization`: a client's `Authorization` reaches
    /// the application unless it holds a Hub credential or a Connect key
    /// the Hub knows.
    pub pass_authorization: bool,
    /// `[compat] connect_identity`: each request of a signed-in viewer
    /// carries `RStudio-Connect-Credentials`, for applications written for
    /// Posit Connect (stage 3b §6).
    pub connect_identity: bool,
    /// Whether this release cannot read the space's owner (DL-4): a node of a
    /// newer release serves it, and this proxy answers `503`.
    pub elsewhere: bool,
}

/// The answer of [`SpaceResolver::resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    Found(SpaceRoute),
    /// No space has this name.
    NotFound,
    /// The answer is not known: the database cannot be reached and the
    /// name is not in the cache.
    Unavailable,
}

/// Finds a space by one of its addresses: the label of a host name, the
/// segment of a path, or the whole host name of a custom domain. The hub
/// implements it over the store, with a cache so that proxying survives a
/// database outage.
pub trait SpaceResolver: Send + Sync {
    fn resolve<'a>(&'a self, address: &'a str) -> PortFuture<'a, Resolved>;
}

impl SpaceRoute {
    /// The space at the address the request came in on.
    pub const fn place(&self) -> openseat_types::ports::Place {
        openseat_types::ports::Place {
            space_id: self.space_id,
            address_id: self.address_id,
        }
    }
}

/// Why a host name does not name a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostError {
    /// The host is not one label under the content domain. Answer `421`.
    NotContentHost,
    /// The host is under the content domain, but its label cannot be the
    /// name of a space. Answer `404`.
    NoSuchSpace,
}

/// A host as it is compared: lower case, without its port and without the
/// dot that may end a full name. `None` for a host that is empty or has
/// characters no host name has.
pub fn normalize_host(host: &str) -> Option<String> {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        // An IPv6 literal: `[::1]` or `[::1]:8443`.
        let (addr, after) = rest.split_once(']')?;
        if !(after.is_empty() || is_port(after.strip_prefix(':')?)) {
            return None;
        }
        return Some(format!("[{}]", addr.to_ascii_lowercase()));
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if is_port(port) => name,
            Some(_) => return None,
            None => host,
        }
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    let fine = !name.is_empty()
        && name.len() <= 253
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    fine.then(|| name.to_ascii_lowercase())
}

fn is_port(text: &str) -> bool {
    !text.is_empty() && text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit())
}

/// The port of a `Host` value, if it names one.
pub fn host_port(host: &str) -> Option<u16> {
    let host = host.trim();
    let after = match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']')?.1.strip_prefix(':')?,
        None => host.rsplit_once(':')?.1,
    };
    after.parse().ok()
}

/// The space name in a host name: the single label in front of the content
/// domain. The port is ignored, letters are compared without case, and a
/// trailing dot is accepted.
pub fn space_of_host(host: &str, content_domain: &str) -> Result<SpaceName, HostError> {
    let domain = normalize_host(content_domain).ok_or(HostError::NotContentHost)?;
    let host = normalize_host(host).ok_or(HostError::NotContentHost)?;
    let label = host
        .strip_suffix(&domain)
        .and_then(|rest| rest.strip_suffix('.'))
        .ok_or(HostError::NotContentHost)?;
    if label.is_empty() || label.contains('.') {
        // The domain itself, or a name two levels below it. A wildcard
        // certificate covers neither, and no space lives there.
        return Err(HostError::NotContentHost);
    }
    label.parse().map_err(|_| HostError::NoSuchSpace)
}

/// Why a path does not name a space, in `same-origin` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// The path is not under `/s/<something>`: it belongs to the Hub.
    NotSpacePath,
    /// The path is under `/s/`, but its first segment cannot be the name
    /// of a space. Answer `404`.
    NoSuchSpace,
}

/// A path under `/s/<space>` taken apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpacePath {
    pub name: SpaceName,
    /// The prefix the space is served under: `/s/<space>`.
    pub base: String,
    /// What follows the prefix: empty, or a path that begins with `/`.
    /// This is the path the instance is asked for.
    pub rest: String,
}

/// The space a path names in `same-origin` mode: the segment after `/s/`.
/// The name is compared as it is written: no percent-decoding and no
/// folding of case, because a browser scopes cookies by the written path.
pub fn space_of_path(path: &str) -> Result<SpacePath, PathError> {
    let prefix = openseat_types::api::meta::SAME_ORIGIN_PREFIX;
    let after = path
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or(PathError::NotSpacePath)?;
    let (segment, rest) = match after.find('/') {
        Some(at) => after.split_at(at),
        None => (after, ""),
    };
    if segment.is_empty() {
        return Err(PathError::NotSpacePath);
    }
    let name: SpaceName = segment.parse().map_err(|_| PathError::NoSuchSpace)?;
    Ok(SpacePath {
        base: format!("{prefix}/{segment}"),
        name,
        rest: rest.to_owned(),
    })
}

/// Why a path on the content host of `host` mode does not name an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentPathError {
    /// The path has an encoded separator or a dot segment. Answer `400`.
    NotNormal,
    /// No address can be at this path. Answer `404`.
    NoSuchSpace,
}

/// A path on the content host taken apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentPath {
    /// The value of the address: the segment after `/s/`, or the first
    /// segment for an alias.
    pub address: SpaceName,
    /// Whether the path has the form of an alias, `/<alias>/`, and not
    /// that of a generated address, `/s/<space>/`.
    pub alias: bool,
    /// The prefix the address is served under: `/s/<space>` or `/<alias>`.
    pub base: String,
    /// What follows the prefix: empty, or a path that begins with `/`.
    pub rest: String,
}

/// Whether a path is in the one form the proxy takes apart in `host` mode:
/// no separator written as `%2F` or `%5C`, no backslash, and no `.` or `..`
/// segment, written plainly or with `%2E`. A browser resolves dot segments
/// before it asks, so an honest request has none; with one, the proxy and
/// the browser would disagree about which space a path, and so a cookie,
/// belongs to.
pub fn is_normal_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") || lower.contains('\\') {
        return false;
    }
    !lower.split('/').any(|segment| {
        let plain = segment.replace("%2e", ".");
        plain == "." || plain == ".."
    })
}

/// The address a path names in `host` mode: `/s/<space>` for the address
/// made from a space's name, `/<alias>` for an alias. The value is compared
/// as it is written: no percent-decoding and no folding of case.
pub fn address_of_content_path(path: &str) -> Result<ContentPath, ContentPathError> {
    if !is_normal_path(path) {
        return Err(ContentPathError::NotNormal);
    }
    if let Ok(found) = space_of_path(path) {
        return Ok(ContentPath {
            address: found.name,
            alias: false,
            base: found.base,
            rest: found.rest,
        });
    }
    let after = path
        .strip_prefix('/')
        .ok_or(ContentPathError::NoSuchSpace)?;
    let (segment, rest) = match after.find('/') {
        Some(at) => after.split_at(at),
        None => (after, ""),
    };
    // `s` is the prefix of generated addresses and never an alias; it is a
    // reserved name, so no address has it.
    if segment == openseat_types::api::meta::SAME_ORIGIN_PREFIX.trim_start_matches('/') {
        return Err(ContentPathError::NoSuchSpace);
    }
    let address: SpaceName = segment.parse().map_err(|_| ContentPathError::NoSuchSpace)?;
    Ok(ContentPath {
        base: format!("/{segment}"),
        address,
        alias: true,
        rest: rest.to_owned(),
    })
}

/// Whether a path of the Hub's host is given to the proxy in
/// `same-origin` mode: everything under `/s/<something>`.
pub fn is_space_path(path: &str) -> bool {
    !matches!(space_of_path(path), Err(PathError::NotSpacePath))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOMAIN: &str = "apps.example.com";

    fn name(host: &str) -> Result<String, HostError> {
        space_of_host(host, DOMAIN).map(|n| n.as_str().to_owned())
    }

    #[test]
    fn the_label_in_front_of_the_content_domain_is_the_space() {
        assert_eq!(name("sales.apps.example.com").unwrap(), "sales");
        assert_eq!(name("a-1.apps.example.com").unwrap(), "a-1");
    }

    #[test]
    fn case_a_port_and_a_trailing_dot_do_not_matter() {
        assert_eq!(name("Sales.Apps.Example.COM").unwrap(), "sales");
        assert_eq!(name("sales.apps.example.com:8443").unwrap(), "sales");
        assert_eq!(name("sales.apps.example.com.").unwrap(), "sales");
        assert_eq!(name("sales.apps.example.com.:443").unwrap(), "sales");
        assert_eq!(
            space_of_host("sales.apps.example.com", "Apps.Example.com.")
                .unwrap()
                .as_str(),
            "sales"
        );
    }

    #[test]
    fn a_host_outside_the_content_domain_is_not_a_space_host() {
        for host in [
            "apps.example.com",
            ".apps.example.com",
            "hub.example.com",
            "sales.apps.example.com.evil.net",
            "salesapps.example.com",
            "evilapps.example.com",
            "a.b.apps.example.com",
            "sales.apps.example.org",
            "",
            "localhost",
            "127.0.0.1",
            "[::1]:443",
            "sales.apps.example.com:port",
            "sales.apps.example.com:",
            "sales.apps.example.com:123456",
            "sales.apps.example.com/x",
            "sales.apps.example.com@evil.net",
            "sales.apps.example.com..",
            "sales .apps.example.com",
            "s\u{e4}les.apps.example.com",
        ] {
            assert_eq!(name(host), Err(HostError::NotContentHost), "{host:?}");
        }
    }

    #[test]
    fn a_label_that_cannot_be_a_space_name_is_no_space() {
        for host in [
            "1abc.apps.example.com",
            "-a.apps.example.com",
            "a_b.apps.example.com",
            &format!("{}.apps.example.com", "a".repeat(64)),
        ] {
            assert_eq!(name(host), Err(HostError::NoSuchSpace), "{host:?}");
        }
    }

    #[test]
    fn the_segment_after_the_prefix_is_the_space_and_the_rest_is_its_path() {
        let found = space_of_path("/s/sales/report/2").unwrap();
        assert_eq!(found.name.as_str(), "sales");
        assert_eq!(found.base, "/s/sales");
        assert_eq!(found.rest, "/report/2");
        assert_eq!(space_of_path("/s/sales/").unwrap().rest, "/");
        assert_eq!(space_of_path("/s/sales").unwrap().rest, "");
        // What follows is the application's, whatever it looks like.
        assert_eq!(space_of_path("/s/a/s/b/").unwrap().rest, "/s/b/");
        assert_eq!(space_of_path("/s/a//x").unwrap().rest, "//x");
    }

    #[test]
    fn a_path_outside_the_prefix_belongs_to_the_hub() {
        for path in [
            "/",
            "/s",
            "/s/",
            "/s//a/",
            "/sales/",
            "/sx/sales/",
            "/api/v1/meta",
            "/auth/signin",
            "s/sales/",
            "//s/sales/",
            "/S/sales/",
            "",
        ] {
            assert_eq!(
                space_of_path(path).unwrap_err(),
                PathError::NotSpacePath,
                "{path:?}"
            );
            assert!(!is_space_path(path), "{path:?}");
        }
    }

    #[test]
    fn a_segment_that_is_not_a_space_name_as_written_is_no_space() {
        for path in [
            "/s/Sales/",
            "/s/%73ales/",
            "/s/sales%2Fx/",
            "/s/../api/v1/meta",
            "/s/./x",
            "/s/.openseat/callback",
            "/s/1abc/",
            "/s/a b/",
            "/s/sales;x/",
            "/s/sales\\x/",
        ] {
            assert_eq!(
                space_of_path(path).unwrap_err(),
                PathError::NoSuchSpace,
                "{path:?}"
            );
            // Still the proxy's to answer, with `404`: never the Hub's API.
            assert!(is_space_path(path), "{path:?}");
        }
    }

    #[test]
    fn ports_are_read_from_names_and_address_literals() {
        assert_eq!(host_port("a.example.com:8443"), Some(8443));
        assert_eq!(host_port("a.example.com"), None);
        assert_eq!(host_port("[::1]:8080"), Some(8080));
        assert_eq!(host_port("[::1]"), None);
        assert_eq!(host_port("a.example.com:99999"), None);
        assert_eq!(normalize_host("[::1]:8080").unwrap(), "[::1]");
        assert_eq!(normalize_host("[::1]x"), None);
    }

    #[test]
    fn on_the_content_host_a_name_is_under_s_and_an_alias_is_under_the_root() {
        let found = address_of_content_path("/s/sales/report/2").unwrap();
        assert_eq!(found.address.as_str(), "sales");
        assert!(!found.alias);
        assert_eq!(
            (found.base.as_str(), found.rest.as_str()),
            ("/s/sales", "/report/2")
        );
        assert_eq!(address_of_content_path("/s/sales").unwrap().rest, "");

        let found = address_of_content_path("/shop/cart?x=1").unwrap();
        assert_eq!(found.address.as_str(), "shop");
        assert!(found.alias);
        assert_eq!(
            (found.base.as_str(), found.rest.as_str()),
            ("/shop", "/cart?x=1")
        );
        assert_eq!(address_of_content_path("/shop").unwrap().rest, "");
        assert_eq!(address_of_content_path("/shop/").unwrap().rest, "/");
        // What follows the prefix is the application's.
        assert_eq!(
            address_of_content_path("/shop/s/sales/").unwrap().rest,
            "/s/sales/"
        );
    }

    #[test]
    fn a_path_that_names_no_address_on_the_content_host_is_no_space() {
        for path in [
            "/",
            "",
            "/s",
            "/s/",
            "/s//a/",
            "/s/Sales/",
            "/s/1abc/",
            "/Shop/",
            "/1abc/",
            "//shop/",
            "/.openseat/callback",
            "/s/.openseat/callback",
            "/a b/",
            "/shop;x/",
            "/%73hop/",
            "/favicon.ico",
            "shop/",
        ] {
            assert_eq!(
                address_of_content_path(path).unwrap_err(),
                ContentPathError::NoSuchSpace,
                "{path:?}"
            );
        }
    }

    #[test]
    fn an_encoded_separator_or_a_dot_segment_is_refused_anywhere_in_the_path() {
        for path in [
            "/s/sales/../other/",
            "/s/sales/..",
            "/s/sales/./x",
            "/s/sales/.",
            "/s/../shop/",
            "/../s/sales/",
            "/shop/../s/sales/",
            "/s/sales/%2e%2e/other/",
            "/s/sales/%2E%2E/other/",
            "/s/sales/.%2e/other/",
            "/s/sales/%2e/x",
            "/s/sales%2Fx/",
            "/s/sales/a%2fb",
            "/s%2Fsales/",
            "/shop/a%5Cb",
            "/shop/a%5cb",
            "/shop\\x/",
            "/shop/a\\..\\b",
        ] {
            assert!(!is_normal_path(path), "{path:?}");
            assert_eq!(
                address_of_content_path(path).unwrap_err(),
                ContentPathError::NotNormal,
                "{path:?}"
            );
        }
        // Dots inside a name, and an encoded character that is neither,
        // are the application's own business.
        for path in [
            "/s/sales/a..b",
            "/s/sales/...",
            "/s/sales/.well-known/x",
            "/s/sales/a%20b",
            "/shop/file.tar.gz",
        ] {
            assert!(is_normal_path(path), "{path:?}");
            assert!(address_of_content_path(path).is_ok(), "{path:?}");
        }
    }
}
