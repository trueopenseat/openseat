//! The four pages served on space hosts when no application response can
//! be: access denied, starting, at capacity and error. And, for clients
//! that are not browsers, the same answers as JSON.
//!
//! The pages are self-contained: no external resource, no script except
//! the reload on the starting page, and a content security policy that
//! allows exactly the inline style and script of the page by their hashes.
//! Everything that comes from a request is escaped.

use crate::forward::ProxyBody;
use base64::Engine;
use bytes::Bytes;
use http::header::{
    ACCEPT, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderValue, REFERRER_POLICY,
    RETRY_AFTER, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{HeaderMap, Response, StatusCode};
use http_body_util::{BodyExt, Empty, Full};
use openseat_types::api::ErrorBody;
use openseat_types::error::Error;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use std::time::Duration;

/// One of the proxy's pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Denied,
    Starting,
    Capacity,
    Error,
}

impl Page {
    const ALL: [Page; 4] = [Page::Denied, Page::Starting, Page::Capacity, Page::Error];

    const fn template(self) -> &'static str {
        match self {
            Page::Denied => include_str!("../pages/denied.html"),
            Page::Starting => include_str!("../pages/starting.html"),
            Page::Capacity => include_str!("../pages/capacity.html"),
            Page::Error => include_str!("../pages/error.html"),
        }
    }

    /// The content security policy of the page: nothing may load, and only
    /// the page's own inline style and script may apply.
    pub fn csp(self) -> &'static str {
        static POLICIES: OnceLock<[String; 4]> = OnceLock::new();
        let policies = POLICIES.get_or_init(|| Page::ALL.map(|page| policy(page.template())));
        &policies[self as usize]
    }
}

fn hash_source(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    format!(
        "'sha256-{}'",
        base64::engine::general_purpose::STANDARD.encode(digest)
    )
}

/// The text between a tag pair of a template, if the template has it.
fn inline<'a>(template: &'a str, tag: &str) -> Option<&'a str> {
    let start = template.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = template[start..].find(&format!("</{tag}>"))? + start;
    Some(&template[start..end])
}

fn policy(template: &str) -> String {
    let style = inline(template, "style").map_or("'none'".to_owned(), hash_source);
    let script = inline(template, "script").map_or("'none'".to_owned(), hash_source);
    format!(
        "default-src 'none'; style-src {style}; script-src {script}; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

/// A text as HTML text and as an attribute value.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '`' => out.push_str("&#96;"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// What a page shows.
#[derive(Clone, Debug)]
pub struct PageText<'a> {
    /// The space's name, or the host that was asked for.
    pub space: &'a str,
    pub message: &'a str,
    pub request_id: &'a str,
    /// For the starting page: seconds until it reloads.
    pub retry_s: u64,
}

/// The page's markup. Each placeholder is filled once, with escaped text;
/// text that itself looks like a placeholder is not filled again.
pub fn render(page: Page, text: &PageText<'_>) -> String {
    let mut out = String::new();
    let mut rest = page.template();
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            rest = after;
            continue;
        };
        match &after[..end] {
            "space" => out.push_str(&escape(text.space)),
            "message" => out.push_str(&escape(text.message)),
            "request_id" => out.push_str(&escape(text.request_id)),
            "retry" => out.push_str(&text.retry_s.clamp(1, 3600).to_string()),
            _ => {}
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Whether the client is a browser asking for a page: its `Accept` header
/// prefers `text/html`, that is, names it with a quality no other type
/// exceeds.
pub fn prefers_html(headers: &HeaderMap) -> bool {
    let mut html = 0.0_f32;
    let mut other = 0.0_f32;
    for value in headers.get_all(ACCEPT) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let quality = parts
                .filter_map(|p| p.trim().strip_prefix("q=")?.trim().parse::<f32>().ok())
                .next()
                .unwrap_or(1.0)
                .clamp(0.0, 1.0);
            if media == "text/html" {
                html = html.max(quality);
            } else if !media.is_empty() {
                other = other.max(quality);
            }
        }
    }
    html > 0.0 && html >= other
}

pub fn empty_body() -> ProxyBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed_unsync()
}

pub fn full_body(bytes: impl Into<Bytes>) -> ProxyBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn retry_after(headers: &mut HeaderMap, retry: Option<Duration>) {
    if let Some(retry) = retry {
        headers.insert(RETRY_AFTER, HeaderValue::from(retry.as_secs().max(1)));
    }
}

/// A page as a response.
pub fn html(
    page: Page,
    status: StatusCode,
    text: &PageText<'_>,
    retry: Option<Duration>,
) -> Response<ProxyBody> {
    let mut response = Response::new(full_body(render(page, text)));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(page.csp()),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    retry_after(headers, retry);
    response
}

/// An error as the JSON body of the API, for clients that are not
/// browsers.
pub fn json(
    status: StatusCode,
    error: Error,
    request_id: &str,
    retry: Option<Duration>,
) -> Response<ProxyBody> {
    let body = ErrorBody::from(error).request_id(request_id);
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(full_body(bytes));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    retry_after(headers, retry);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text<'a>(space: &'a str, message: &'a str, request_id: &'a str) -> PageText<'a> {
        PageText {
            space,
            message,
            request_id,
            retry_s: 2,
        }
    }

    #[test]
    fn every_page_shows_the_space_the_message_and_the_request_id() {
        for page in Page::ALL {
            let html = render(page, &text("sales", "A sentence.", "req-123"));
            assert!(html.contains("sales"), "{page:?}");
            assert!(html.contains("A sentence."), "{page:?}");
            assert!(html.contains("Request req-123"), "{page:?}");
            assert!(!html.contains("{{"), "{page:?}: {html}");
        }
    }

    #[test]
    fn request_data_is_never_reflected_unescaped() {
        let hostile = "<script>alert(1)</script>\"'&`{{message}}";
        for page in Page::ALL {
            let html = render(page, &text(hostile, hostile, hostile));
            assert!(!html.contains("<script>alert"), "{page:?}");
            assert!(!html.contains("alert(1)</script>"), "{page:?}");
            assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;&quot;&#39;&amp;&#96;"));
            // A placeholder inside a value is text, not filled again.
            assert_eq!(html.matches("{{message}}").count(), 3, "{page:?}");
        }
    }

    #[test]
    fn the_pages_load_nothing_from_outside() {
        for page in Page::ALL {
            let html = page.template();
            for needle in ["http://", "https://", "src=", "href=", "url(", "@import"] {
                assert!(!html.contains(needle), "{page:?} has {needle}");
            }
            let scripts = html.matches("<script").count();
            assert_eq!(scripts, usize::from(page == Page::Starting), "{page:?}");
            for handler in ["onload", "onclick", "onerror", "javascript:"] {
                assert!(!html.contains(handler), "{page:?} has {handler}");
            }
        }
    }

    #[test]
    fn the_policy_allows_only_the_inline_style_and_script_of_the_page() {
        for page in Page::ALL {
            let csp = page.csp();
            assert!(
                csp.starts_with("default-src 'none'; style-src 'sha256-"),
                "{csp}"
            );
            assert!(!csp.contains("unsafe"), "{csp}");
            assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
            let script = csp.contains("script-src 'sha256-");
            assert_eq!(script, page == Page::Starting, "{csp}");
            if !script {
                assert!(csp.contains("script-src 'none'"), "{csp}");
            }
            // Rendering does not change what the hashes cover.
            let html = render(page, &text("<b>", "<i>", "<u>"));
            assert_eq!(inline(&html, "style"), inline(page.template(), "style"));
            assert_eq!(inline(&html, "script"), inline(page.template(), "script"));
        }
    }

    #[test]
    fn the_starting_page_reloads_after_the_given_time() {
        let mut t = text("sales", "Starting.", "r");
        t.retry_s = 7;
        let html = render(Page::Starting, &t);
        assert!(html.contains("data-retry=\"7\""));
        assert!(html.contains("http-equiv=\"refresh\" content=\"7\""));
        assert!(html.contains("location.reload()"));
    }

    fn accept(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn a_browser_prefers_html_and_other_clients_do_not() {
        for value in [
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            "text/html",
            "TEXT/HTML; q=0.9, application/json;q=0.5",
            "application/json;q=0.9, text/html",
        ] {
            assert!(prefers_html(&accept(value)), "{value}");
        }
        for value in [
            "*/*",
            "application/json",
            "application/json, text/html;q=0.5",
            "text/html;q=0",
            "text/htmlx",
            "",
        ] {
            assert!(!prefers_html(&accept(value)), "{value}");
        }
        assert!(!prefers_html(&HeaderMap::new()));
    }

    #[test]
    fn responses_carry_the_protective_headers() {
        let response = html(
            Page::Capacity,
            StatusCode::SERVICE_UNAVAILABLE,
            &text("s", "m", "r"),
            Some(Duration::from_secs(10)),
        );
        assert_eq!(response.status(), 503);
        let headers = response.headers();
        assert_eq!(headers[RETRY_AFTER], "10");
        assert_eq!(headers[CACHE_CONTROL], "no-store");
        assert_eq!(headers[X_FRAME_OPTIONS], "DENY");
        assert!(headers.contains_key(CONTENT_SECURITY_POLICY));
    }
}
