//! The pages of the Hub host: sign-in, the front page with the list of
//! spaces, and the authorize step of the content-session flow. Self-contained HTML: no script, no external
//! resource, and a policy that forbids both.

pub mod account;
pub mod authorize;
pub mod connect_tokens;
pub mod consent;
pub mod dashboard;
pub mod device;
pub mod home;
pub mod host;
pub mod password;
pub mod provider;
pub mod review;
pub mod saml;
pub mod sessions;
pub mod signin;
pub mod space;
pub mod tokens;

use crate::api::Ctx;
use crate::state::App;
use axum::Router;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use openseat_auth::session::AUTHORIZE_PATH;
use std::sync::Arc;

const TEMPLATE: &str = include_str!("pages/signin.html");
/// The style of every page, served from the Hub host so that the policy
/// can say `style-src 'self'`.
const STYLE: &str = include_str!("pages/style.css");
pub const STYLE_PATH: &str = "/auth/style.css";

pub const SIGNIN_PATH: &str = "/auth/signin";
pub const SIGNOUT_PATH: &str = "/auth/signout";
pub const CHANGE_PATH: &str = "/auth/password";
/// Where the browser is sent to a provider: `/auth/signin/<id>`.
pub const PROVIDER_SIGNIN_ROUTE: &str = "/auth/signin/{id}";
/// Where a provider sends the browser back: `/auth/callback/<id>`. This
/// address, on the Hub's host, is the one registered at the provider.
pub const PROVIDER_CALLBACK_ROUTE: &str = "/auth/callback/{id}";
/// The page where a signed-in user types the code of a CLI sign-in.
pub const DEVICE_PATH: &str = openseat_types::api::device::VERIFICATION_PATH;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(home::show))
        .route(SIGNIN_PATH, get(signin::show).post(signin::submit))
        .route(CHANGE_PATH, post(signin::change))
        .route(SIGNOUT_PATH, post(signin::sign_out))
        .route(AUTHORIZE_PATH, get(authorize::authorize))
        .route(dashboard::DASHBOARD_PATH, get(dashboard::authorize))
        .route(
            dashboard::FRESH_PATH,
            get(dashboard::fresh).post(dashboard::fresh_submit),
        )
        .route(review::REVIEW_ROUTE, get(review::show).post(review::decide))
        .route(review::PROVE_ROUTE, axum::routing::post(review::prove))
        .route(
            PROVIDER_SIGNIN_ROUTE,
            get(provider::begin).post(host::submit),
        )
        .route(PROVIDER_CALLBACK_ROUTE, get(provider::callback))
        .route(
            saml::ACS_ROUTE,
            post(saml::acs).layer(axum::extract::DefaultBodyLimit::max(saml::MAX_ACS_BODY)),
        )
        .route(saml::METADATA_ROUTE, get(saml::metadata))
        .route(DEVICE_PATH, get(device::show).post(device::submit))
        .route(STYLE_PATH, get(style))
        .route(account::ACCOUNT_ROUTE, get(account::show))
        .route(account::CONNECT_ROUTE, post(account::connect))
        .route(account::CALLBACK_ROUTE, get(account::callback))
        .route(account::CONFIRM_ROUTE, post(account::confirm))
        .route(account::DECLINE_ROUTE, post(account::decline))
        .route(account::DISCONNECT_ROUTE, post(account::disconnect))
        .route(account::MAIL_ROUTE, post(account::mail))
        .route(connect_tokens::NEW_ROUTE, get(connect_tokens::new))
        .route(connect_tokens::CREATE_ROUTE, post(connect_tokens::create))
        .route(connect_tokens::REVOKE_ROUTE, post(connect_tokens::revoke))
        .route(
            password::PASSWORD_ROUTE,
            get(password::show).post(password::change),
        )
        .route(
            password::SIGN_OUT_OTHERS_ROUTE,
            post(password::sign_out_others),
        )
        .route(sessions::SESSIONS_ROUTE, get(sessions::show))
        .route(sessions::END_ROUTE, post(sessions::end))
        .route(sessions::END_OTHERS_ROUTE, post(sessions::end_others))
        .route(tokens::TOKENS_ROUTE, get(tokens::show).post(tokens::create))
        .route(tokens::REVOKE_ROUTE, post(tokens::revoke))
        .route(tokens::SIGN_IN_AGAIN_ROUTE, post(tokens::sign_in_again))
        .route(consent::CONNECT_ROUTE, get(consent::show))
        .route(consent::CONSENT_ROUTE, post(consent::decide))
        .route(consent::WITHDRAW_ROUTE, post(consent::withdraw))
        .route(
            space::PAGE_ROUTE,
            get(space::show).fallback(space::not_allowed),
        )
        .route(
            space::BELOW_ROUTE,
            get(space::show_below).fallback(space::not_allowed),
        )
}

async fn style() -> Response {
    let mut response = Response::new(axum::body::Body::from(STYLE));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    response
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

/// The policy of every page (B9): nothing is loaded but the Hub's own
/// style sheet, nothing runs, forms post to the Hub only, and the page
/// cannot be framed.
///
/// `targets` are further form targets, as source expressions. A browser
/// applies `form-action` also to the redirects that follow a form, so the
/// sign-in pages add the hosts of spaces, which a sign-in returns to, and
/// the account page adds the services its connect buttons lead to. With
/// none, the policy is exactly the one of stage 2b §3.
pub fn content_security_policy(targets: &[String]) -> String {
    let mut policy =
        "default-src 'none'; style-src 'self'; frame-ancestors 'none'; form-action 'self'"
            .to_owned();
    for target in targets.iter().filter(|t| !t.is_empty()) {
        policy.push(' ');
        policy.push_str(target);
    }
    policy
}

/// What every page of a Hub with a testing-only backend says after the
/// testing line.
pub const TEST_INSTALLATION_NOTICE: &str =
    "This is a test installation; do not enter real credentials.";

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
    let space_hosts = crate::config::space_host_sources(&app.config);
    page_with_targets(app, ctx, status, title, note, body, &[space_hosts])
}

/// A page whose forms may also lead to `targets` (see
/// [`content_security_policy`]).
pub fn page_with_targets(
    app: &App,
    ctx: &Ctx,
    status: StatusCode,
    title: &str,
    note: Note<'_>,
    body: &str,
    targets: &[String],
) -> Response {
    let note = match note {
        Note::None => String::new(),
        Note::Error(text) => format!("<p class=\"note\" role=\"alert\">{}</p>", escape(text)),
        Note::Info(text) => format!("<p class=\"note info\">{}</p>", escape(text)),
    };
    // The standing warning of a testing-only backend is on every page, the
    // sign-in and consent pages among them. It follows the declaration
    // `testing_only` and nothing else: a backend's warning alone, such as
    // that of a host not probed yet, never shows it (C38).
    let warning = if app.all_capabilities().iter().any(|caps| caps.testing_only) {
        format!(
            "<p class=\"warn\">{}. {}</p>",
            escape(openseat_exec::process::TESTING_ONLY_WARNING),
            escape(TEST_INSTALLATION_NOTICE)
        )
    } else {
        String::new()
    };
    let html = fill(
        TEMPLATE,
        &[
            ("title", &escape(title)),
            ("warning", &warning),
            ("note", &note),
            ("body", body),
            ("request_id", &escape(&ctx.request_id)),
        ],
    );
    let mut response = Response::new(axum::body::Body::from(html));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    let policy = content_security_policy(targets);
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    response
}

/// The status an error is shown with.
pub fn status_of(code: openseat_types::ErrorCode) -> StatusCode {
    code.http_status()
        .and_then(|s| StatusCode::from_u16(s).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// The template with each `{{name}}` replaced by its value, in one pass
/// over the template: a value is never read for placeholders, so one that
/// holds `{{body}}` is shown as it is. A placeholder without a value
/// stays.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 1024);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let known = after.find("}}").and_then(|end| {
            let value = values.iter().find(|(name, _)| *name == &after[..end])?;
            Some((end, value.1))
        });
        match known {
            Some((end, value)) => {
                out.push_str(value);
                rest = &after[end + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Adds a `Set-Cookie` header, beside any the response has.
pub fn add_cookie(response: &mut Response, cookie: Option<String>) {
    if let Some(value) = cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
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
    fn a_value_that_holds_a_placeholder_is_shown_as_it_is() {
        let template = "<h1>{{title}}</h1>{{note}}<main>{{body}}</main><i>{{request_id}}</i>";
        let html = fill(
            template,
            &[
                ("title", "{{body}}"),
                ("note", "{{request_id}} {{title}}"),
                ("body", "<p>{{note}}{{request_id}}</p>"),
                ("request_id", "r-1"),
            ],
        );
        assert_eq!(
            html,
            "<h1>{{body}}</h1>{{request_id}} {{title}}<main><p>{{note}}{{request_id}}</p></main>\
             <i>r-1</i>"
        );
        // What is no placeholder of the template stays.
        assert_eq!(
            fill("a {{ b {{x}} }} {{unknown}} {{", &[("x", "1")]),
            "a {{ b 1 }} {{unknown}} {{"
        );
        assert_eq!(fill("{{x}}{{x}}", &[("x", "é")]), "éé");
        // Every placeholder of the real template has a value in `page`.
        for name in ["title", "warning", "note", "body", "request_id"] {
            assert!(TEMPLATE.contains(&format!("{{{{{name}}}}}")), "{name}");
        }
    }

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
        assert!(!TEMPLATE.contains("<style"));
        assert!(TEMPLATE.contains("<link rel=\"stylesheet\" href=\"/auth/style.css\">"));
        assert!(!STYLE.contains("url(") && !STYLE.contains("@import"));
        assert_eq!(
            content_security_policy(&[]),
            "default-src 'none'; style-src 'self'; frame-ancestors 'none'; form-action 'self'"
        );
        assert_eq!(
            content_security_policy(&[String::new()]),
            content_security_policy(&[])
        );
    }

    #[test]
    fn a_form_may_be_followed_to_the_hosts_of_spaces_and_nowhere_else() {
        let policy = content_security_policy(&["https://*.example-apps.com".to_owned()]);
        assert!(
            policy.ends_with("; form-action 'self' https://*.example-apps.com"),
            "{policy}"
        );
        assert!(policy.contains("default-src 'none'"));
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
