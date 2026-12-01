//! The pages of the Hub host: sign-in, and the authorize step of the
//! content-session flow. Self-contained HTML: no script, no external
//! resource, and a policy that forbids both.

pub mod authorize;
pub mod signin;

use crate::api::Ctx;
use crate::state::App;
use axum::Router;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use openseat_auth::session::AUTHORIZE_PATH;
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};

const TEMPLATE: &str = include_str!("pages/signin.html");

pub const SIGNIN_PATH: &str = "/auth/signin";
pub const SIGNOUT_PATH: &str = "/auth/signout";
pub const CHANGE_PATH: &str = "/auth/password";

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(signin::home))
        .route(SIGNIN_PATH, get(signin::show).post(signin::submit))
        .route(CHANGE_PATH, post(signin::change))
        .route(SIGNOUT_PATH, post(signin::sign_out))
        .route(AUTHORIZE_PATH, get(authorize::authorize))
}

/// Text as it may stand in HTML, in an element or a quoted attribute.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// The policy of every page: nothing is loaded, nothing runs, only the
/// page's own style applies, forms post to the Hub only, and the page
/// cannot be framed.
pub fn content_security_policy() -> &'static str {
    static POLICY: OnceLock<String> = OnceLock::new();
    POLICY.get_or_init(|| {
        let style = TEMPLATE
            .split_once("<style>")
            .and_then(|(_, rest)| rest.split_once("</style>"))
            .map_or("", |(style, _)| style);
        let hash = STANDARD.encode(Sha256::digest(style.as_bytes()));
        format!(
            "default-src 'none'; style-src 'sha256-{hash}'; form-action 'self'; \
             frame-ancestors 'none'; base-uri 'none'"
        )
    })
}

/// What a page says besides its form.
pub enum Note<'a> {
    None,
    Error(&'a str),
    Info(&'a str),
}

/// A page of the Hub host. `body` is HTML the caller built from escaped
/// parts.
pub fn page(
    app: &App,
    ctx: &Ctx,
    status: StatusCode,
    title: &str,
    note: Note<'_>,
    body: &str,
) -> Response {
    let note = match note {
        Note::None => String::new(),
        Note::Error(text) => format!("<p class=\"note\" role=\"alert\">{}</p>", escape(text)),
        Note::Info(text) => format!("<p class=\"note info\">{}</p>", escape(text)),
    };
    // The standing warning of a testing-only backend is on every page.
    let warning = match app.backend.capabilities().warning {
        Some(_) => format!(
            "<p class=\"warn\">{}</p>",
            escape(openseat_exec::process::TESTING_ONLY_WARNING)
        ),
        None => String::new(),
    };
    let html = TEMPLATE
        .replace("{{title}}", &escape(title))
        .replace("{{warning}}", &warning)
        .replace("{{note}}", &note)
        .replace("{{body}}", body)
        .replace("{{request_id}}", &escape(&ctx.request_id));
    let mut response = Response::new(axum::body::Body::from(html));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(content_security_policy()),
    );
    response
}

/// A redirect to another address. `303` after a form was posted, so that
/// the browser fetches the target with `GET`.
pub fn redirect(status: StatusCode, to: &str) -> Response {
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = status;
    if let Ok(value) = HeaderValue::from_str(to) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_loads_nothing_and_runs_nothing() {
        assert!(!TEMPLATE.contains("<script"));
        assert!(!TEMPLATE.contains("http://"));
        assert!(!TEMPLATE.contains("https://"));
        assert!(!TEMPLATE.contains("url("));
        assert!(
            !TEMPLATE.contains(" style="),
            "inline styles need a looser policy"
        );
        let policy = content_security_policy();
        assert!(policy.starts_with("default-src 'none'; style-src 'sha256-"));
        assert!(!policy.contains("unsafe"));
        assert!(policy.contains("form-action 'self'"));
        assert!(policy.contains("frame-ancestors 'none'"));
    }

    #[test]
    fn text_is_escaped_for_elements_and_attributes() {
        assert_eq!(
            escape("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
    }
}
