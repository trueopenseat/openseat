//! Content sessions: the cookies on a space's host, the reserved path, and
//! the two ends of the flow that gives a browser its content session.
//!
//! A browser that arrives at a space without a content session is sent to
//! the Hub host with a signed `state`, which is also kept in a short-lived
//! cookie. The Hub host checks sign-in and access and sends the browser
//! back to `/.openseat/callback` with a one-time code. The callback is
//! honoured only if the `state` in its query equals the one in the cookie;
//! then the code is exchanged for the content-session cookie and the
//! browser goes to the path the verified state names.
//!
//! Whatever the callback decides, it answers with a redirect to an address
//! without the code, and the code is used up: no page is ever shown at an
//! address that carries a code. A flow that failed ends at
//! `/.openseat/refused`.
//!
//! In `host` mode the session is good on the whole content host, which
//! every space shares, so the code must not be readable by a space's page.
//! There the Hub's own page posts the code to `/.openseat/callback` at the
//! root of the content host, outside every space, and the proxy takes the
//! form only from the Hub's origin ([`finish_posted`]). The reasons are
//! with `finish_host_session` in `openseat-auth`.

use crate::forward::ProxyBody;
use crate::pages::empty_body;
use http::header::{CACHE_CONTROL, COOKIE, HeaderValue, LOCATION, REFERRER_POLICY, SET_COOKIE};
use http::{HeaderMap, Response, StatusCode};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::SpaceId;
use openseat_types::ports::{AccessDecider, AuthCode, Place, ReturnPath, StateValue};

/// Everything under this path on a space's host belongs to the Hub and is
/// never forwarded to an instance.
pub const RESERVED_PREFIX: &str = "/.openseat";

/// Where the Hub host sends the browser back to.
pub const CALLBACK_PATH: &str = "/.openseat/callback";

/// Where a flow that failed ends: a page that says so, at an address
/// without a code.
pub const REFUSED_PATH: &str = "/.openseat/refused";

/// What the page at [`REFUSED_PATH`] says.
pub const REFUSED_MESSAGE: &str =
    "The sign-in for this space did not complete or has expired. Open the space again.";

/// The most bytes of a posted callback that are read.
pub const POSTED_LIMIT: usize = 8 * 1024;

/// Seconds a flow may take: the life of the state cookie.
const STATE_LIFE_S: u64 = 600;

/// Where the output of a variant of a document is served, under each
/// address of its space (stage 3d, C17). Unlike the rest of the reserved
/// path, it is answered after the origin and access checks, and it is
/// never forwarded to an instance either (C29).
pub const VARIANTS_PREFIX: &str = "/.openseat/variants";

/// Whether a path is reserved for the Hub. The first segment counts also
/// when it is written otherwise than plainly: with escapes, decoded once
/// or twice (`/%2Eopenseat/`, `/%252Eopenseat/`), with a `;` parameter or
/// a NUL after the name, with an over-long UTF-8 form of a character, or
/// in another letter case. An application that reads its path in any of
/// those ways must not receive what the Hub keeps for itself.
pub fn is_reserved(path: &str) -> bool {
    let plain = path
        .strip_prefix(RESERVED_PREFIX)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    plain
        || first_segment_canonical(path)
            .is_some_and(|first| first.eq_ignore_ascii_case(&RESERVED_PREFIX.as_bytes()[1..]))
}

/// The first segment of `path` as the most lenient reader would take it:
/// percent-decoded up to twice, cut at a decoded `/` or `\`, at `;` and at
/// NUL, with over-long UTF-8 forms of ASCII characters read as those
/// characters. `None` when the path does not begin with `/`.
fn first_segment_canonical(path: &str) -> Option<Vec<u8>> {
    let rest = path.strip_prefix('/')?;
    let mut bytes = rest.split('/').next().unwrap_or("").as_bytes().to_vec();
    for _ in 0..2 {
        if !bytes.contains(&b'%') {
            break;
        }
        match percent_decoded(&bytes) {
            Some(decoded) => bytes = decoded,
            None => break,
        }
    }
    let bytes = without_overlong(&bytes);
    let end = bytes
        .iter()
        .position(|b| matches!(b, b'/' | b'\\' | b';' | 0))
        .unwrap_or(bytes.len());
    Some(bytes[..end].to_vec())
}

/// `bytes` with each `%XX` decoded; `None` for a broken escape.
fn percent_decoded(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = bytes.get(at + 1..at + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    Some(out)
}

/// `bytes` with the over-long two- and three-byte UTF-8 forms of ASCII
/// characters (`C0 AE` for `.`) replaced by those characters, as a lax
/// decoder would read them.
fn without_overlong(bytes: &[u8]) -> Vec<u8> {
    let continuation = |b: Option<&u8>| b.copied().filter(|b| b & 0xC0 == 0x80);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let lead = bytes[at];
        if matches!(lead, 0xC0 | 0xC1)
            && let Some(next) = continuation(bytes.get(at + 1))
        {
            out.push(((lead & 0x01) << 6) | (next & 0x3F));
            at += 2;
            continue;
        }
        // The three-byte forms of an ASCII character: `E0`, then `80` or
        // `81`, then a continuation byte.
        if lead == 0xE0
            && let (Some(one), Some(two)) = (
                continuation(bytes.get(at + 1)),
                continuation(bytes.get(at + 2)),
            )
            && one <= 0x81
        {
            out.push(((one & 0x01) << 6) | (two & 0x3F));
            at += 3;
            continue;
        }
        out.push(lead);
        at += 1;
    }
    out
}

/// Whether a path has a `.` or `..` segment, plainly, percent-encoded or
/// before a `;` parameter, or a `\`, plainly or percent-encoded. Such a
/// path is refused in every mode: an application or a server behind it
/// could read it as another path than the one the Hub checked.
pub fn has_dot_segment_or_backslash(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.contains('\\') || lower.contains("%5c") || lower.contains("%255c") {
        return true;
    }
    lower.split('/').any(|segment| {
        let segment = segment.split(';').next().unwrap_or("");
        let plain = segment.replace("%252e", ".").replace("%2e", ".");
        plain == "." || plain == ".."
    })
}

/// A path under [`VARIANTS_PREFIX`], as it was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VariantPath<'a> {
    /// The segment that names the variant, not decoded; empty when there
    /// is none. Only a valid variant name is ever looked up.
    pub name: &'a str,
    /// The path inside the variant's output, beginning with `/`; empty
    /// when the name ends the path.
    pub rest: &'a str,
}

/// The variant a path asks for, if it is under [`VARIANTS_PREFIX`] as
/// written there, without escapes.
pub fn variant_path(path: &str) -> Option<VariantPath<'_>> {
    let after = path.strip_prefix(VARIANTS_PREFIX)?;
    if after.is_empty() {
        return Some(VariantPath { name: "", rest: "" });
    }
    let after = after.strip_prefix('/')?;
    let (name, rest) = after.split_at(after.find('/').unwrap_or(after.len()));
    Some(VariantPath { name, rest })
}

/// The Hub's cookies on a space's host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieKind {
    /// The content session.
    Content,
    /// The signed routing value.
    Route,
    /// The `state` of a flow in progress.
    State,
}

impl CookieKind {
    const fn base_name(self) -> &'static str {
        match self {
            CookieKind::Content => "openseat_content",
            CookieKind::Route => "openseat_route",
            CookieKind::State => "openseat_state",
        }
    }
}

/// Builds and reads the cookies, by the same rules as the Hub host's
/// sign-in cookie: over HTTPS a cookie has the `__Host-` prefix and
/// `Secure`. Over plain HTTP no cookie is used, unless
/// `server.allow_insecure_cookies` is true; then it has neither, because a
/// browser refuses a `__Host-` cookie that is not `Secure`.
///
/// In `same-origin` mode every space is on the Hub's host, so a cookie is
/// limited to the space's path instead, with [`Cookies::under`]. A
/// `__Host-` cookie must have `Path=/`, so such a cookie has the
/// `__Secure-` prefix. The path keeps one space's cookies out of the
/// requests for another; it does not protect them from another space's
/// page, which shares the origin. That is what the mode gives up.
///
/// In `host` mode, with [`Cookies::on_content_host`], the content session
/// and the state are cookies of the whole content host, because one
/// content session serves every address there. Only the routing value is
/// a space's own: its cookie is named after the space and limited to the
/// path of the address.
#[derive(Clone, Copy, Debug)]
pub struct Cookies<'a> {
    allow_insecure: bool,
    /// The path prefix of the space; empty at the root of a host.
    base: &'a str,
    /// `host` mode: the space whose address this is.
    on_content_host: Option<SpaceId>,
}

impl Cookies<'static> {
    pub fn new(allow_insecure_cookies: bool) -> Self {
        Self {
            allow_insecure: allow_insecure_cookies,
            base: "",
            on_content_host: None,
        }
    }
}

impl<'a> Cookies<'a> {
    /// The same rules for a space served under the path prefix `base`,
    /// such as `/s/sales`. An empty `base` is the root of a host.
    #[must_use]
    pub fn under(self, base: &str) -> Cookies<'_> {
        Cookies {
            allow_insecure: self.allow_insecure,
            base,
            on_content_host: None,
        }
    }

    /// The rules of `host` mode for the address of `space` served under
    /// `base`, such as `/s/sales` or `/shop`.
    #[must_use]
    pub fn on_content_host(self, base: &str, space: SpaceId) -> Cookies<'_> {
        Cookies {
            allow_insecure: self.allow_insecure,
            base,
            on_content_host: Some(space),
        }
    }

    /// Whether the cookie of this kind is one for the whole host, with
    /// `Path=/`.
    fn host_wide(&self, kind: CookieKind) -> bool {
        self.base.is_empty() || (self.on_content_host.is_some() && kind != CookieKind::Route)
    }

    /// The path prefix these cookies are limited to; empty at the root.
    pub fn base(&self) -> &'a str {
        self.base
    }

    /// The cookie's name on such a request; `None` when no cookie may be
    /// used on it.
    pub fn name(&self, kind: CookieKind, https: bool) -> Option<String> {
        // Where spaces share the content host, the routing cookies of two
        // spaces must not have one name: a browser sends both to a path
        // under both prefixes, such as an alias inside another's path.
        let base_name = match (kind, self.on_content_host) {
            (CookieKind::Route, Some(space)) => format!("{}_{space}", kind.base_name()),
            _ => kind.base_name().to_owned(),
        };
        if https {
            let prefix = if self.host_wide(kind) {
                "__Host-"
            } else {
                "__Secure-"
            };
            Some(format!("{prefix}{base_name}"))
        } else if self.allow_insecure {
            Some(base_name)
        } else {
            None
        }
    }

    fn attributes(&self, kind: CookieKind, https: bool) -> String {
        let secure = if https { " Secure;" } else { "" };
        let path = if self.host_wide(kind) { "" } else { self.base };
        format!("HttpOnly;{secure} SameSite=Lax; Path={path}/")
    }

    /// The `Set-Cookie` value that sets the cookie. `None` when no cookie
    /// may be set, or the value could not be a cookie value.
    pub fn set(&self, kind: CookieKind, value: &str, https: bool) -> Option<String> {
        let name = self.name(kind, https)?;
        let plain = !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'"' | b'\\'));
        if !plain {
            return None;
        }
        let attributes = self.attributes(kind, https);
        Some(match kind {
            CookieKind::State => format!("{name}={value}; {attributes}; Max-Age={STATE_LIFE_S}"),
            _ => format!("{name}={value}; {attributes}"),
        })
    }

    /// The `Set-Cookie` value that removes the cookie.
    pub fn clear(&self, kind: CookieKind, https: bool) -> Option<String> {
        let name = self.name(kind, https)?;
        Some(format!(
            "{name}=; {}; Max-Age=0",
            self.attributes(kind, https)
        ))
    }

    /// The cookie's value in a request. `None` when it is absent, empty,
    /// or sent twice: of two values neither can be trusted.
    pub fn read(&self, headers: &HeaderMap, kind: CookieKind, https: bool) -> Option<String> {
        let name = self.name(kind, https)?;
        let mut found = None;
        for header in headers.get_all(COOKIE) {
            let Ok(text) = header.to_str() else {
                continue;
            };
            for pair in text.split(';') {
                let Some((n, v)) = pair.trim().split_once('=') else {
                    continue;
                };
                if n == name {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(v);
                }
            }
        }
        found.filter(|v| !v.is_empty()).map(str::to_owned)
    }
}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|d| d as u8)
}

/// The value of a query parameter, percent-decoded. `None` when it is
/// absent, given twice, or not valid.
pub fn query_param(query: &str, name: &str) -> Option<String> {
    let mut found = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key != name {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let bytes = value.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let high = hex(*bytes.get(i + 1)?)?;
                let low = hex(*bytes.get(i + 2)?)?;
                decoded.push(high << 4 | low);
                i += 3;
            } else {
                decoded.push(bytes[i]);
                i += 1;
            }
        }
        found = Some(String::from_utf8(decoded).ok()?);
    }
    found
}

/// Compares two secrets without stopping at the first difference.
pub fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn redirect(location: &str) -> Option<Response<ProxyBody>> {
    redirect_with(StatusCode::FOUND, location)
}

fn redirect_with(status: StatusCode, location: &str) -> Option<Response<ProxyBody>> {
    let mut response = Response::new(empty_body());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(LOCATION, HeaderValue::from_str(location).ok()?);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    Some(response)
}

fn add_cookie(response: &mut Response<ProxyBody>, cookie: &str) {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        response.headers_mut().append(SET_COOKIE, value);
    }
}

fn no_cookies() -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        "This space needs sign-in, and sign-in needs HTTPS. Open the space with https://, or ask the operator to put the Hub behind HTTPS.",
    )
}

/// Begins the flow: the redirect to the Hub host, with the state cookie.
/// `path_and_query` is where the browser was going.
pub async fn begin(
    access: &dyn AccessDecider,
    cookies: Cookies<'_>,
    at: Place,
    path_and_query: &str,
    https: bool,
) -> Result<Response<ProxyBody>, Error> {
    if cookies.name(CookieKind::State, https).is_none() {
        return Err(no_cookies());
    }
    let return_path = ReturnPath::or_root(path_and_query);
    let start = access.begin_content_session(at, &return_path).await;
    let broken = || {
        Error::new(
            ErrorCode::StorageDatabaseUnavailable,
            "Sign-in could not be started. Try again in a moment.",
        )
    };
    let mut response = redirect(start.redirect.as_str()).ok_or_else(broken)?;
    // On the content host the callback is a form the Hub's page posts,
    // which a browser sends without this cookie; nothing reads it there.
    if cookies.on_content_host.is_none() {
        let cookie = cookies
            .set(CookieKind::State, start.state.expose(), https)
            .ok_or_else(broken)?;
        add_cookie(&mut response, &cookie);
    }
    Ok(response)
}

/// The answer to a callback that failed: a redirect to the page at
/// [`REFUSED_PATH`] under `base`, so that no page is shown at an address
/// with a code in it. `status` is `302` after a `GET` and `303` after a
/// form.
pub fn refused(base: &str, status: StatusCode) -> Response<ProxyBody> {
    redirect_with(status, &format!("{base}{REFUSED_PATH}")).unwrap_or_else(|| {
        let mut response = Response::new(empty_body());
        *response.status_mut() = StatusCode::FORBIDDEN;
        response
    })
}

/// Ends the flow at the callback of an address: checks the state against
/// the cookie, exchanges the code, sets the content-session cookie and
/// redirects to the path the verified state names.
///
/// Every outcome is a redirect to an address without the code, and a code
/// that came is used up whatever else is wrong with the request, also
/// when the state cookie is missing or another: a code that was shown to
/// this address once is good for nothing afterwards.
pub async fn finish(
    access: &dyn AccessDecider,
    cookies: Cookies<'_>,
    at: Place,
    headers: &HeaderMap,
    query: &str,
    https: bool,
) -> Response<ProxyBody> {
    let mut response = match exchange(access, cookies, at, headers, query, https).await {
        Some(response) => response,
        None => refused(cookies.base(), StatusCode::FOUND),
    };
    clear_state(&mut response, cookies, https);
    response
}

async fn exchange(
    access: &dyn AccessDecider,
    cookies: Cookies<'_>,
    at: Place,
    headers: &HeaderMap,
    query: &str,
    https: bool,
) -> Option<Response<ProxyBody>> {
    let code = query_param(query, "code").filter(|code| !code.is_empty());
    let state = query_param(query, "state");
    let cookie = cookies.read(headers, CookieKind::State, https);
    // The state in the query must be the one this browser was given.
    // Without this, a link made by someone else could sign the viewer in
    // to a session of that person's choosing.
    let matching = match (&state, &cookie) {
        (Some(state), Some(cookie)) => same(state, cookie),
        _ => false,
    };
    let code = AuthCode::new(code?);
    if !matching {
        // Used up, with a state that fits no code.
        let _ = access
            .finish_content_session(at, &code, &StateValue::new(""))
            .await;
        return None;
    }
    let grant = access
        .finish_content_session(at, &code, &StateValue::new(cookie?))
        .await
        .ok()?;
    let session = cookies.set(CookieKind::Content, grant.session.expose(), https)?;
    // `ReturnPath` is a path on this host by construction. Where spaces
    // share a host it must also be inside this space; anything else goes
    // to the space's front page.
    let front = format!("{}/", cookies.base());
    let wanted = grant.return_path.as_str();
    let landing = if stays_under(wanted, &front) {
        wanted
    } else {
        &front
    };
    let mut response = redirect(landing)?;
    add_cookie(&mut response, &session);
    Some(response)
}

/// Ends the flow in `host` mode: the form the Hub's page posted to the
/// root of the content host. `origin_is_hub` says whether the request's
/// one `Origin` header is the Hub's origin; a browser sends that header
/// with every form posted across origins, so a form from any other page,
/// of a space or of another site, is not taken. `body` is the form.
///
/// A code that came is used up whatever else is wrong, and every outcome
/// is a `303` to an address that carries nothing.
pub async fn finish_posted(
    access: &dyn AccessDecider,
    cookies: Cookies<'_>,
    origin_is_hub: bool,
    body: &[u8],
    https: bool,
) -> Response<ProxyBody> {
    let form = std::str::from_utf8(body).unwrap_or("");
    let code = query_param(form, "code").filter(|code| !code.is_empty());
    let state = query_param(form, "state").unwrap_or_default();
    let Some(code) = code else {
        return refused("", StatusCode::SEE_OTHER);
    };
    let code = AuthCode::new(code);
    if !origin_is_hub {
        let _ = access
            .finish_host_session(&code, &StateValue::new(""))
            .await;
        return refused("", StatusCode::SEE_OTHER);
    }
    let granted = access
        .finish_host_session(&code, &StateValue::new(state))
        .await
        .ok()
        .and_then(|grant| {
            let session = cookies.set(CookieKind::Content, grant.session.expose(), https)?;
            let wanted = grant.return_path.as_str();
            let landing = if stays_under(wanted, &grant.front) {
                wanted
            } else {
                &grant.front
            };
            let mut response = redirect_with(StatusCode::SEE_OTHER, landing)?;
            add_cookie(&mut response, &session);
            Some(response)
        });
    granted.unwrap_or_else(|| refused("", StatusCode::SEE_OTHER))
}

/// Whether a browser sent to `target` arrives under `front`, the space's
/// own path ending in `/`. A browser resolves `..` segments, written
/// plainly or percent-encoded, before it asks, so a target with one is
/// refused wherever spaces share a host.
fn stays_under(target: &str, front: &str) -> bool {
    if !target.starts_with(front) {
        return false;
    }
    if front == "/" {
        return true;
    }
    let path = target.split(['?', '#']).next().unwrap_or(target);
    !path.split('/').any(|segment| {
        let plain = segment.to_ascii_lowercase().replace("%2e", ".");
        plain == ".."
    })
}

/// Removes the state cookie with a response.
pub fn clear_state(response: &mut Response<ProxyBody>, cookies: Cookies<'_>, https: bool) {
    if let Some(clear) = cookies.clear(CookieKind::State, https) {
        add_cookie(response, &clear);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie_header(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn only_the_reserved_path_and_what_is_under_it_is_reserved() {
        for path in [
            "/.openseat",
            "/.openseat/",
            "/.openseat/callback",
            "/.openseat/x/y",
        ] {
            assert!(is_reserved(path), "{path}");
        }
        for path in [
            "/",
            "/.openseatx",
            "/a/.openseat/callback",
            "/.open",
            "/openseat/",
            "/%2eopenseatx/",
            "/%zz",
            "/a%2f.openseat",
        ] {
            assert!(!is_reserved(path), "{path}");
        }
        // The same segment written with escapes is the Hub's too.
        for path in [
            "/%2eopenseat",
            "/%2Eopenseat/variants/a/",
            "/.%6Fpenseat/callback",
            "/.openseat%2fvariants/a/",
            "/.openseat%5Cx",
        ] {
            assert!(is_reserved(path), "{path}");
        }
        // And so is every other way a lenient reader could take it for
        // `.openseat`: decoded twice, cut at a parameter or a NUL, an
        // over-long UTF-8 dot, another letter case (L1 of the review).
        for path in [
            "/%252eopenseat/variants/a/",
            "/%252Eopenseat",
            "/%25%32%65openseat/x",
            "/.openseat;x/variants/a/",
            "/.openseat;/x",
            "/%2eopenseat%3bx/",
            "/.openseat%00/x",
            "/.openseat%2500/x",
            "/%c0%aeopenseat/x",
            "/.%C1%AFpenseat/x",
            "/%e0%80%aeopenseat/x",
            "/.%E0%81%AFpenseat/x",
            "/%25c0%25aeopenseat/x",
            "/.OpenSeat/x",
            "/.OPENSEAT",
        ] {
            assert!(is_reserved(path), "{path}");
        }
        for path in [
            "/.openseatx;y/",
            "/%c0%afopenseat/",
            "/x;.openseat/",
            "/%2e%2eopenseat/",
        ] {
            assert!(!is_reserved(path), "{path}");
        }
    }

    #[test]
    fn dot_segments_and_backslashes_are_found_however_written() {
        for path in [
            "/x/../.openseat/variants/a/",
            "/./.openseat/x",
            "/..",
            "/.",
            "/x/%2e%2e/y",
            "/x/%2E./y",
            "/x/.%2e",
            "/%2e/.openseat/x",
            "/x/..;/y",
            "/x/.;a/y",
            "/x/%252e%252e/y",
            "/.openseat\\variants",
            "/x%5cy",
            "/x%5Cy",
            "/x%255cy",
        ] {
            assert!(has_dot_segment_or_backslash(path), "{path}");
        }
        for path in [
            "/",
            "/x/...",
            "/x/.hidden/y",
            "/x/a..b",
            "/x/..a",
            "/.openseat/variants/a/",
            "/x%2fy",
            "/x;y/z",
        ] {
            assert!(!has_dot_segment_or_backslash(path), "{path}");
        }
    }

    #[test]
    fn a_variant_path_is_only_the_plain_one() {
        let path = |name, rest| Some(VariantPath { name, rest });
        assert_eq!(variant_path("/.openseat/variants/apac/"), path("apac", "/"));
        assert_eq!(variant_path("/.openseat/variants/apac"), path("apac", ""));
        assert_eq!(
            variant_path("/.openseat/variants/apac/site_libs/a.js"),
            path("apac", "/site_libs/a.js")
        );
        assert_eq!(variant_path("/.openseat/variants"), path("", ""));
        assert_eq!(variant_path("/.openseat/variants/"), path("", ""));
        assert_eq!(variant_path("/.openseat/variants//x"), path("", "/x"));
        assert_eq!(
            variant_path("/.openseat/variants/ap%2Fac/"),
            path("ap%2Fac", "/")
        );
        for other in [
            "/.openseat/variantsx/a/",
            "/.openseat/callback",
            "/%2eopenseat/variants/a/",
            "/.openseat%2fvariants/a/",
            "/a/.openseat/variants/a/",
        ] {
            assert_eq!(variant_path(other), None, "{other}");
        }
    }

    #[test]
    fn cookies_have_the_attributes_of_the_specification() {
        let cookies = Cookies::new(false);
        assert_eq!(
            cookies.set(CookieKind::Content, "abc", true).unwrap(),
            "__Host-openseat_content=abc; HttpOnly; Secure; SameSite=Lax; Path=/"
        );
        assert_eq!(
            cookies.set(CookieKind::Route, "a.b", true).unwrap(),
            "__Host-openseat_route=a.b; HttpOnly; Secure; SameSite=Lax; Path=/"
        );
        assert_eq!(
            cookies.set(CookieKind::State, "a.b", true).unwrap(),
            "__Host-openseat_state=a.b; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600"
        );
        assert_eq!(
            cookies.clear(CookieKind::State, true).unwrap(),
            "__Host-openseat_state=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0"
        );
    }

    #[test]
    fn under_a_path_prefix_cookies_are_limited_to_the_space_s_path() {
        let all = Cookies::new(true);
        let cookies = all.under("/s/sales");
        // `__Host-` demands `Path=/`; a browser would drop the cookie.
        assert_eq!(
            cookies.set(CookieKind::Content, "abc", true).unwrap(),
            "__Secure-openseat_content=abc; HttpOnly; Secure; SameSite=Lax; Path=/s/sales/"
        );
        assert_eq!(
            cookies.set(CookieKind::State, "a.b", false).unwrap(),
            "openseat_state=a.b; HttpOnly; SameSite=Lax; Path=/s/sales/; Max-Age=600"
        );
        assert_eq!(
            cookies.clear(CookieKind::Route, true).unwrap(),
            "__Secure-openseat_route=; HttpOnly; Secure; SameSite=Lax; Path=/s/sales/; Max-Age=0"
        );
        assert_eq!(
            cookies
                .read(
                    &cookie_header("__Secure-openseat_content=xyz"),
                    CookieKind::Content,
                    true
                )
                .as_deref(),
            Some("xyz")
        );
        // The name of the other mode is not this mode's cookie.
        assert_eq!(
            cookies.read(
                &cookie_header("__Host-openseat_content=xyz"),
                CookieKind::Content,
                true
            ),
            None
        );
        assert_eq!(
            Cookies::new(false)
                .under("/s/a")
                .name(CookieKind::Content, false),
            None
        );
    }

    #[test]
    fn on_the_content_host_the_session_is_the_host_s_and_the_routing_cookie_the_space_s() {
        let space = SpaceId::new();
        let cookies = Cookies::new(false).on_content_host("/s/sales", space);
        assert_eq!(
            cookies.set(CookieKind::Content, "v", true).unwrap(),
            "__Host-openseat_content=v; HttpOnly; Secure; SameSite=Lax; Path=/"
        );
        assert_eq!(
            cookies.set(CookieKind::State, "v", true).unwrap(),
            "__Host-openseat_state=v; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600"
        );
        // A `__Host-` cookie must have `Path=/`; this one has the path of
        // the address, so it carries `__Secure-`.
        assert_eq!(
            cookies.set(CookieKind::Route, "v", true).unwrap(),
            format!(
                "__Secure-openseat_route_{space}=v; HttpOnly; Secure; SameSite=Lax; Path=/s/sales/"
            )
        );
        assert_eq!(
            cookies.clear(CookieKind::Content, true).unwrap(),
            "__Host-openseat_content=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0"
        );
        // Under an alias only the path of the routing cookie differs.
        let at_alias = Cookies::new(false).on_content_host("/shop", space);
        assert!(
            at_alias
                .set(CookieKind::Route, "v", true)
                .unwrap()
                .ends_with("Path=/shop/")
        );
        assert_eq!(
            at_alias.name(CookieKind::Route, true),
            cookies.name(CookieKind::Route, true)
        );
        assert_eq!(
            at_alias.name(CookieKind::Content, true).as_deref(),
            Some("__Host-openseat_content")
        );
        // The routing cookie of another space is not read as this one's.
        let other = SpaceId::new();
        let mut headers = HeaderMap::new();
        let sent = format!(
            "__Secure-openseat_route_{other}=theirs; __Secure-openseat_route=nameless; \
             __Host-openseat_content=mine"
        );
        headers.insert(COOKIE, HeaderValue::from_str(&sent).unwrap());
        assert_eq!(cookies.read(&headers, CookieKind::Route, true), None);
        assert_eq!(
            cookies.read(&headers, CookieKind::Content, true).as_deref(),
            Some("mine")
        );
        // Over plain HTTP that the operator allowed, no prefix.
        let insecure = Cookies::new(true).on_content_host("/s/sales", space);
        assert_eq!(
            insecure.name(CookieKind::Route, false),
            Some(format!("openseat_route_{space}"))
        );
        assert_eq!(
            Cookies::new(false)
                .on_content_host("/s/sales", space)
                .name(CookieKind::Route, false),
            None
        );
    }

    #[test]
    fn a_return_path_must_stay_inside_the_space_where_spaces_share_a_host() {
        for (target, front) in [
            ("/", "/"),
            ("/a/../b?x=..", "/"),
            ("/s/sales/", "/s/sales/"),
            ("/s/sales/report?next=/s/other/../x", "/s/sales/"),
            ("/s/sales/a..b/", "/s/sales/"),
        ] {
            assert!(stays_under(target, front), "{target}");
        }
        for target in [
            "/",
            "/s/sales",
            "/s/other/",
            "/s/salesx/",
            "/auth/signin",
            "/s/sales/../other/",
            "/s/sales/x/../../other/",
            "/s/sales/%2e%2e/other/",
            "/s/sales/.%2E/other/",
            "/s/sales/..",
        ] {
            assert!(!stays_under(target, "/s/sales/"), "{target}");
        }
    }

    #[test]
    fn no_cookie_is_used_over_plain_http_unless_the_operator_allows_it() {
        let strict = Cookies::new(false);
        assert_eq!(strict.set(CookieKind::Content, "abc", false), None);
        assert_eq!(
            strict.read(
                &cookie_header("openseat_content=abc"),
                CookieKind::Content,
                false
            ),
            None
        );
        let lax = Cookies::new(true);
        assert_eq!(
            lax.set(CookieKind::Content, "abc", false).unwrap(),
            "openseat_content=abc; HttpOnly; SameSite=Lax; Path=/"
        );
        // Over HTTPS only the prefixed name counts, whatever is allowed.
        assert_eq!(
            lax.read(
                &cookie_header("openseat_content=abc"),
                CookieKind::Content,
                true
            ),
            None
        );
    }

    #[test]
    fn a_value_that_could_break_the_header_is_not_set() {
        let cookies = Cookies::new(false);
        for value in [
            "",
            "a;b",
            "a b",
            "a\r\nSet-Cookie: x=1",
            "a,b",
            "a\"b",
            "\u{e4}",
        ] {
            assert_eq!(
                cookies.set(CookieKind::Content, value, true),
                None,
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_cookie_sent_twice_or_empty_is_not_read() {
        let cookies = Cookies::new(false);
        let read = |value| cookies.read(&cookie_header(value), CookieKind::Content, true);
        assert_eq!(
            read("theme=dark; __Host-openseat_content=xyz; a=b").as_deref(),
            Some("xyz")
        );
        assert_eq!(
            read("__Host-openseat_content=a; __Host-openseat_content=b"),
            None
        );
        assert_eq!(read("__Host-openseat_content="), None);
        assert_eq!(read("x__Host-openseat_content=a"), None);
        let mut two = cookie_header("__Host-openseat_content=a");
        two.append(
            COOKIE,
            HeaderValue::from_static("__Host-openseat_content=b"),
        );
        assert_eq!(cookies.read(&two, CookieKind::Content, true), None);
    }

    #[test]
    fn query_parameters_are_decoded_and_must_be_given_once() {
        assert_eq!(
            query_param("code=abc&state=x.y", "code").as_deref(),
            Some("abc")
        );
        assert_eq!(
            query_param("code=a%2Fb%3d", "code").as_deref(),
            Some("a/b=")
        );
        assert_eq!(query_param("state=x", "code"), None);
        assert_eq!(query_param("code=a&code=a", "code"), None);
        assert_eq!(query_param("code=%zz", "code"), None);
        assert_eq!(query_param("code=%4", "code"), None);
        assert_eq!(query_param("code=%ff", "code"), None);
        assert_eq!(query_param("code", "code").as_deref(), Some(""));
    }

    #[test]
    fn secrets_are_compared_in_full() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
        assert!(!same("", "a"));
    }
}
