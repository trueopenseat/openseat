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

use http::HeaderMap;
use http::header::COOKIE;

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
                arrival.holder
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
