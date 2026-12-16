//! The answer of a node that does not hold the space a request is for
//! (stage 5, C75, C98, C110).
//!
//! A space with `capacity.nodes = "one"` runs on one node of the cluster,
//! its holder. A request that reaches another node is sent on: where each
//! space has a host of its own (`subdomain` mode) and a browser asks for a
//! page, the answer is a redirect to the same address that sets the
//! cookie the balancer routes by, naming the holder. Anything else is a
//! `503` that names the holder in a header.
//!
//! The address of the redirect is made from the space's routed host and
//! the request's path and query, never from a forwarded header: a client
//! cannot send the browser elsewhere with one. A short cookie of the Hub's
//! catches a second arrival at a node that does not hold the space, which
//! is a balancer that ignores the cookie: that one is a `503`, and the
//! browser is not redirected again.
//!
//! The cookie's value is the holder's name (C98), unless a
//! [`BalancerRoute`] says what it is: behind Traefik on a cluster the Hub
//! computes Traefik's own value for the holder's replica (stage 6, piece
//! 6.3-C; C63). The same route lets a draining replica send a browser it
//! does not keep to an active replica (C80 mapped onto Traefik, which
//! knows only up and down).

use http::HeaderMap;
use http::header::COOKIE;
use openseat_types::ports::PortFuture;

/// The name of the Hub's cookie that says a redirect was just made.
pub const LOOP_COOKIE: &str = "openseat_elsewhere";

/// The header of a `503` that names the node that holds the space.
pub const HOLDER_HEADER: &str = "x-openseat-held-by";

/// How long, in seconds, the loop cookie lives.
const LOOP_SECONDS: u32 = 10;

/// What is known of a request at a node that does not hold its space.
#[derive(Clone, Debug)]
pub struct Arrival<'a> {
    /// `cluster.balancer_cookie`: the name the balancer routes by.
    pub balancer_cookie: Option<&'a str>,
    /// Whether the space has a host of its own: `subdomain` mode.
    pub own_host: bool,
    /// A `GET` of a browser that accepts HTML, and no WebSocket.
    pub page: bool,
    /// The space's routed host, as the resolver found it.
    pub host: &'a str,
    /// The request's path and query.
    pub target: &'a str,
    /// The holder's name.
    pub holder: &'a str,
    /// The value of the balancer's cookie that brings a browser to the
    /// holder, when it is not the holder's name (C63).
    pub value: Option<&'a str>,
    /// The request carried the loop cookie.
    pub looped: bool,
    /// Whether the Hub's addresses are `https`: the cookies are `Secure`.
    /// Only a Hub that allows insecure cookies (development) says no.
    pub secure: bool,
}

/// The answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// `307` to `location` with these `Set-Cookie` values.
    Redirect {
        location: String,
        cookies: Vec<String>,
    },
    /// `503` `node.space_elsewhere` with the holder's name in
    /// [`HOLDER_HEADER`].
    Refuse,
}

/// Whether a name may be a cookie's name or value as written here.
fn plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// What a node that does not hold the space answers.
pub fn answer(arrival: &Arrival<'_>) -> Answer {
    let Some(name) = arrival.balancer_cookie.filter(|name| plain(name)) else {
        return Answer::Refuse;
    };
    if !arrival.own_host
        || !arrival.page
        || arrival.looped
        || !plain(arrival.holder)
        || !arrival.value.is_none_or(plain)
        || !arrival.target.starts_with('/')
        || arrival.target.starts_with("//")
        || arrival.host.is_empty()
    {
        return Answer::Refuse;
    }
    let (scheme, secure) = if arrival.secure {
        ("https", " Secure;")
    } else {
        ("http", "")
    };
    Answer::Redirect {
        location: format!("{scheme}://{}{}", arrival.host, arrival.target),
        cookies: vec![
            format!(
                "{name}={}; Path=/;{secure} HttpOnly; SameSite=Lax",
                arrival.value.unwrap_or(arrival.holder)
            ),
            format!(
                "{LOOP_COOKIE}=1; Path=/;{secure} HttpOnly; SameSite=Lax; Max-Age={LOOP_SECONDS}"
            ),
        ],
    }
}

/// Whether the request carries the loop cookie.
pub fn is_looped(headers: &HeaderMap) -> bool {
    headers.get_all(COOKIE).iter().any(|value| {
        value.to_str().is_ok_and(|text| {
            text.split(';').any(|pair| {
                pair.trim()
                    .split_once('=')
                    .is_some_and(|(name, _)| name == LOOP_COOKIE)
            })
        })
    })
}

/// The value of the cookie `name` that the request carries, if any; the
/// first one when it carries several.
pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(COOKIE).iter().find_map(|value| {
        let text = value.to_str().ok()?;
        text.split(';').find_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            (key == name).then(|| value.trim().to_owned())
        })
    })
}

/// Where a draining node sends a browser it does not keep (C80 behind a
/// balancer that knows only up and down, piece 6.3-C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moving {
    /// The value of the balancer's cookie that brings a browser to this
    /// node: a browser that carries it is one of this node's, and stays.
    pub own: String,
    /// The value that brings a browser to an active node.
    pub to: String,
}

/// What the balancer's cookie holds when it is not a node's name: behind
/// Traefik on a cluster, a value the Hub computes for each replica (stage
/// 6, piece 6.3-C; C63). The Hub gives one to the proxy with
/// `ProxyService::route_with`; without one the value is the holder's name.
pub trait BalancerRoute: Send + Sync + 'static {
    /// The value that brings a browser to the node `holder`. `None` when
    /// it is not known now: the request is then refused with `503` and
    /// the holder's name, as without a cookie.
    fn value_for<'a>(&'a self, holder: &'a str) -> PortFuture<'a, Option<String>>;

    /// While this node drains: this node's own value and an active
    /// node's, so that a page request for `space` without this node's own
    /// value is sent to the active node. `None` while the node does not
    /// drain, for a space kept on one node (its holder's redirect sends
    /// the browser, and a move first would end in the loop cookie's
    /// `503`), or when no value is known.
    fn moving_new(&self, space: openseat_types::id::SpaceId) -> PortFuture<'_, Option<Moving>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrival() -> Arrival<'static> {
        Arrival {
            balancer_cookie: Some("SERVERID"),
            own_host: true,
            page: true,
            host: "sales.apps.example.com",
            target: "/report?year=2026",
            holder: "node-b",
            value: None,
            looped: false,
            secure: true,
        }
    }

    #[test]
    fn a_page_in_subdomain_mode_is_sent_to_the_holder() {
        let Answer::Redirect { location, cookies } = answer(&arrival()) else {
            panic!("not a redirect");
        };
        assert_eq!(location, "https://sales.apps.example.com/report?year=2026");
        assert_eq!(
            cookies[0],
            "SERVERID=node-b; Path=/; Secure; HttpOnly; SameSite=Lax"
        );
        assert!(cookies[1].starts_with("openseat_elsewhere=1;"));
        assert!(!cookies[0].to_ascii_lowercase().contains("domain"));
    }

    #[test]
    fn a_value_given_for_the_holder_is_the_cookie_s_value() {
        let mut a = arrival();
        a.value = Some("fe7ede2e879baccb");
        let Answer::Redirect { cookies, .. } = answer(&a) else {
            panic!("not a redirect");
        };
        assert_eq!(
            cookies[0],
            "SERVERID=fe7ede2e879baccb; Path=/; Secure; HttpOnly; SameSite=Lax"
        );
        // A value that could break the header line is never written.
        a.value = Some("a; Domain=example.com");
        assert_eq!(answer(&a), Answer::Refuse);
        a.value = Some("");
        assert_eq!(answer(&a), Answer::Refuse);
    }

    #[test]
    fn the_value_of_a_cookie_is_read_by_its_exact_name() {
        let mut headers = HeaderMap::new();
        headers.append(
            COOKIE,
            "a=b; openseat_lbx=1; openseat_lb=fe7e".parse().unwrap(),
        );
        assert_eq!(
            cookie_value(&headers, "openseat_lb").as_deref(),
            Some("fe7e")
        );
        assert_eq!(cookie_value(&headers, "openseat"), None);
        assert_eq!(cookie_value(&HeaderMap::new(), "openseat_lb"), None);
    }

    #[test]
    fn a_hub_with_insecure_cookies_sends_to_http_and_sets_no_secure_cookie() {
        let mut a = arrival();
        a.secure = false;
        let Answer::Redirect { location, cookies } = answer(&a) else {
            panic!("not a redirect");
        };
        assert!(location.starts_with("http://"));
        assert!(cookies.iter().all(|c| !c.contains("Secure")), "{cookies:?}");
    }

    #[test]
    fn everything_else_is_refused() {
        for change in [
            |a: &mut Arrival<'_>| a.own_host = false,
            |a: &mut Arrival<'_>| a.page = false,
            |a: &mut Arrival<'_>| a.balancer_cookie = None,
            |a: &mut Arrival<'_>| a.looped = true,
            |a: &mut Arrival<'_>| a.holder = "a;b",
            |a: &mut Arrival<'_>| a.target = "//evil.example/",
        ] {
            let mut a = arrival();
            change(&mut a);
            assert_eq!(answer(&a), Answer::Refuse);
        }
    }

    #[test]
    fn the_loop_cookie_is_found() {
        let mut headers = HeaderMap::new();
        headers.append(COOKIE, "a=b; openseat_elsewhere=1".parse().unwrap());
        assert!(is_looped(&headers));
        assert!(!is_looped(&HeaderMap::new()));
    }
}
