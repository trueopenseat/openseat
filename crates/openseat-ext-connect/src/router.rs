//! The request table of §2: which requests under `/__api__` are served,
//! which answer a deliberate `501`, and the label each is counted under.
//!
//! The table is matched by hand rather than by the HTTP library's router,
//! so that the label of a request, the counter it raises and the answer it
//! gets come from one place, and an unknown path can never become a label
//! (C25).

use crate::auth;
use crate::error::{ConnectError, json};
use crate::inner::{Caller, InnerApi};
use crate::settings::{self, Runtime};
use crate::users;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use std::sync::Arc;

/// Where the extension answers on the Hub host.
pub const PREFIX: &str = "/__api__";

/// What the Hub tells the extension about itself. Configuration only: the
/// extension acts through the Hub's API alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerInfo {
    /// The Hub's version, for `server_settings`' `about`.
    pub hub_version: String,
    /// Whether the operator allows public spaces.
    pub public_spaces: bool,
}

/// A request of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Known {
    ServerSettings,
    ServerSettingsApplications,
    ServerSettingsScheduler,
    ServerSettingsRuntime(Runtime),
    ServerSettingsNodejs,
    V1User,
    UsersCurrent,
    Me,
    OauthIntegrations,
    /// `POST /tokens`: RStudio's sign-in dialog (C16).
    Tokens,
    /// The legacy create, upload, deploy and update of clients older than
    /// the oldest supported (C20).
    Legacy(&'static str),
    /// A known request this server does not serve, with its label.
    NotServed(&'static str),
    Other,
}

impl Known {
    fn label(self) -> &'static str {
        match self {
            Known::ServerSettings => "server_settings",
            Known::ServerSettingsApplications => "server_settings_applications",
            Known::ServerSettingsScheduler => "server_settings_scheduler",
            Known::ServerSettingsRuntime(Runtime::Python) => "v1_server_settings_python",
            Known::ServerSettingsRuntime(Runtime::R) => "v1_server_settings_r",
            Known::ServerSettingsRuntime(Runtime::Quarto) => "v1_server_settings_quarto",
            Known::ServerSettingsNodejs => "v1_server_settings_nodejs",
            Known::V1User => "v1_user",
            Known::UsersCurrent => "users_current",
            Known::Me => "me",
            Known::OauthIntegrations => "v1_oauth_integrations",
            Known::Tokens => "tokens",
            Known::Legacy(label) | Known::NotServed(label) => label,
            Known::Other => "other",
        }
    }
}

/// The segments of a path under the prefix, without empty ones at the
/// ends: `/__api__/v1/user/` gives `["v1", "user"]`. `None` for a path
/// outside the prefix.
fn segments(path: &str) -> Option<Vec<&str>> {
    let rest = path.strip_prefix(PREFIX)?;
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let rest = rest.trim_start_matches('/');
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() {
        return Some(Vec::new());
    }
    Some(rest.split('/').collect())
}

fn classify(method: &Method, path: &str) -> Known {
    let Some(segs) = segments(path) else {
        return Known::Other;
    };
    let get = *method == Method::GET;
    let post = *method == Method::POST;
    match (segs.as_slice(), method) {
        (["server_settings"], _) if get => Known::ServerSettings,
        (["server_settings", "applications"], _) if get => Known::ServerSettingsApplications,
        (["server_settings", "scheduler"] | ["server_settings", "scheduler", _], _) if get => {
            Known::ServerSettingsScheduler
        }
        (["v1", "server_settings", "python"], _) if get => {
            Known::ServerSettingsRuntime(Runtime::Python)
        }
        (["v1", "server_settings", "r"], _) if get => Known::ServerSettingsRuntime(Runtime::R),
        (["v1", "server_settings", "quarto"], _) if get => {
            Known::ServerSettingsRuntime(Runtime::Quarto)
        }
        (["v1", "server_settings", "nodejs"], _) if get => Known::ServerSettingsNodejs,
        (["v1", "user"], _) if get => Known::V1User,
        (["users", "current"], _) if get => Known::UsersCurrent,
        (["me"], _) if get => Known::Me,
        (["v1", "oauth", "integrations"], _) if get => Known::OauthIntegrations,
        (["tokens"], _) if post => Known::Tokens,
        (["applications"], _) if post => Known::Legacy("applications_create"),
        (["applications", _, "upload"], _) if post => Known::Legacy("applications_upload"),
        (["applications", _, "deploy"], _) if post => Known::Legacy("applications_deploy"),
        (["applications", _], _) if post => Known::Legacy("applications_update"),
        (["v1", "content", _, "vanity"], &Method::PUT) => Known::NotServed("v1_content_vanity_put"),
        (["v1", "content", _, "vanity"], _) if get => Known::NotServed("v1_content_vanity_get"),
        (["v1", "content", _], &Method::DELETE) => Known::NotServed("v1_content_delete"),
        (["v1", "content", _, "bundles", _, "download"], _) if get => {
            Known::NotServed("v1_content_bundle_download")
        }
        (["v1", "content", _, "permissions"], _) if get => {
            Known::NotServed("v1_content_permissions")
        }
        (["v1", "content", _, "tags"], _) if get => Known::NotServed("v1_content_tags"),
        (["v1", "content", _, "build"], _) if post => Known::NotServed("v1_content_build"),
        _ => Known::Other,
    }
}

/// The label a request is counted under: one of the table's fixed labels,
/// or `other`.
pub fn route_label(method: &Method, path: &str) -> &'static str {
    classify(method, path).label()
}

#[derive(Clone)]
struct Shared {
    api: Arc<dyn InnerApi>,
    info: Arc<ServerInfo>,
}

/// The routes of the extension, to be mounted on the Hub host. Every
/// request under [`PREFIX`] is answered here.
pub fn routes(api: Arc<dyn InnerApi>, info: ServerInfo) -> Router {
    let shared = Shared {
        api,
        info: Arc::new(info),
    };
    Router::new()
        .route(PREFIX, any(handle))
        .route(&format!("{PREFIX}/"), any(handle))
        .route(&format!("{PREFIX}/{{*rest}}"), any(handle))
        .with_state(shared)
}

async fn handle(State(shared): State<Shared>, request: Request) -> Response {
    // The body is not read by any request of this piece; the parts are
    // what the answer needs, and they may be held across the inner calls.
    let (parts, _body) = request.into_parts();
    let known = classify(&parts.method, parts.uri.path());
    match answer(&shared, known, &parts).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

fn ok(value: &serde_json::Value) -> Response {
    json(StatusCode::OK, value)
}

async fn answer(
    shared: &Shared,
    known: Known,
    request: &axum::http::request::Parts,
) -> Result<Response, ConnectError> {
    let headers = &request.headers;
    match known {
        // No key needed; a key, a wrong key or `X-Auth-Token` is ignored.
        Known::ServerSettings => return Ok(ok(&settings::server_settings(&shared.info))),
        Known::Tokens => return Err(ConnectError::not_implemented(helpful_text(headers))),
        Known::Legacy(_) => {
            return Err(ConnectError::not_implemented(
                "This server does not take the legacy deployment requests of older clients. Use \
                 rsconnect-python 1.28.1 or later, or rsconnect 1.8.0 or later.",
            ));
        }
        Known::NotServed(_) | Known::Other => {
            return Err(ConnectError::not_implemented(format!(
                "This True Open Seat Hub does not serve {} {} of Posit Connect's API. Use the \
                 Hub's own CLI, `openseat`, for it.",
                request.method,
                shown_path(request.uri.path()),
            )));
        }
        _ => {}
    }
    let key = auth::key(headers)?;
    let caller = Caller {
        api: shared.api.as_ref(),
        outer: &request.extensions,
        key: &key,
    };
    match known {
        Known::V1User => Ok(ok(&users::current(&caller, false).await?)),
        Known::UsersCurrent | Known::Me => Ok(ok(&users::current(&caller, true).await?)),
        Known::ServerSettingsRuntime(runtime) => {
            Ok(ok(&settings::runtime(&caller, runtime).await?))
        }
        // These need a valid key and nothing of the Hub: the key is
        // checked by reading the caller's own account.
        Known::ServerSettingsApplications => {
            users::current(&caller, false).await?;
            Ok(ok(&settings::applications(&shared.info)))
        }
        Known::ServerSettingsScheduler => {
            users::current(&caller, false).await?;
            Ok(ok(&settings::scheduler()))
        }
        Known::OauthIntegrations => {
            users::current(&caller, false).await?;
            Ok(ok(&serde_json::json!([])))
        }
        // Publisher accepts only a `404` here (§2).
        Known::ServerSettingsNodejs => {
            users::current(&caller, false).await?;
            Err(ConnectError::not_found())
        }
        _ => Err(ConnectError::not_found()),
    }
}

/// A path as an answer may show it: printable ASCII, at most 200
/// characters.
fn shown_path(path: &str) -> String {
    let mut shown: String = path
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { '?' })
        .take(200)
        .collect();
    if path.len() > 200 {
        shown.push_str("...");
    }
    shown
}

/// The host the request was addressed to, with its port, if it is one a
/// text may show; RStudio registers the server under that name.
fn request_host(headers: &HeaderMap) -> String {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| {
            !h.is_empty()
                && h.len() <= 260
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        })
        .unwrap_or("<hub host>")
        .to_owned()
}

/// The answer to RStudio's sign-in dialog (C16).
pub fn helpful_text(headers: &HeaderMap) -> String {
    let host = request_host(headers);
    format!(
        "This True Open Seat Hub does not support signing in from this dialog.\n\
         Create a token for Posit Connect's clients on your account page\n\
         (https://{host}/auth/account) and register it.\n\
         In RStudio's R console:\n  \
         rsconnect::addServer(\"https://{host}\", name = \"{host}\")\n  \
         rsconnect::connectApiUser(server = \"{host}\", apiKey = \"<token>\")\n\
         Then use the Publish button and pick that account.\n\
         In Positron or VS Code: add a credential in Posit Publisher and choose \"API Key\"."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_has_a_fixed_label_and_others_share_one() {
        let get = Method::GET;
        let post = Method::POST;
        for (method, path, label) in [
            (&get, "/__api__/server_settings", "server_settings"),
            (&get, "/__api__/server_settings/", "server_settings"),
            (
                &get,
                "/__api__/server_settings/scheduler/python-shiny",
                "server_settings_scheduler",
            ),
            (&get, "/__api__/v1/user", "v1_user"),
            (&get, "/__api__/users/current", "users_current"),
            (&get, "/__api__/me", "me"),
            (&post, "/__api__/tokens", "tokens"),
            (
                &post,
                "/__api__/applications/12/deploy",
                "applications_deploy",
            ),
            (&post, "/__api__/applications/12", "applications_update"),
            (
                &Method::PUT,
                "/__api__/v1/content/abc/vanity",
                "v1_content_vanity_put",
            ),
            (
                &Method::DELETE,
                "/__api__/v1/content/abc",
                "v1_content_delete",
            ),
            (
                &get,
                "/__api__/v1/content/abc/permissions",
                "v1_content_permissions",
            ),
            (
                &get,
                "/__api__/v1/server_settings/nodejs",
                "v1_server_settings_nodejs",
            ),
            (&get, "/__api__/v1/invented/path", "other"),
            (&get, "/__api__", "other"),
            (&post, "/__api__/v1/user", "other"),
            (&get, "/__api__x/v1/user", "other"),
            (&get, "/__api__/tokens", "other"),
        ] {
            assert_eq!(route_label(method, path), label, "{method} {path}");
        }
    }

    #[test]
    fn the_helpful_text_names_the_host_the_request_was_sent_to() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "hub.example.org:8443".parse().unwrap());
        let text = helpful_text(&headers);
        assert!(text.contains("rsconnect::addServer(\"https://hub.example.org:8443\""));
        assert!(text.contains("rsconnect::connectApiUser(server = \"hub.example.org:8443\""));
        assert!(text.contains("\"API Key\""));
        headers.insert(header::HOST, "evil\"host".parse().unwrap());
        assert!(helpful_text(&headers).contains("<hub host>"));
    }

    #[test]
    fn a_shown_path_is_printable_and_short() {
        assert_eq!(shown_path("/__api__/x y"), "/__api__/x?y");
        assert_eq!(shown_path(&"a".repeat(300)).len(), 203);
    }
}
