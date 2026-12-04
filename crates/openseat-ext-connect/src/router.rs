//! The request table of §2: which requests under `/__api__` are served,
//! which answer a deliberate `501`, and the label each is counted under.
//!
//! The table is matched by hand rather than by the HTTP library's router,
//! so that the label of a request, the counter it raises and the answer it
//! gets come from one place, and an unknown path can never become a label
//! (C25).

use crate::auth;
use crate::bundles;
use crate::check;
use crate::content;
use crate::deploy;
use crate::environment;
use crate::error::{CODE_OTHER, ConnectError, json};
use crate::inner::{Caller, InnerApi};
use crate::legacy;
use crate::settings::{self, Runtime};
use crate::slots::PerUser;
use crate::tasks;
use crate::users;
use axum::Router;
use axum::body::Body;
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
    /// The Hub's own origin, for example `https://hub.example.com`, for
    /// the address of a space's page.
    pub hub_origin: String,
    /// The operator's `limits.uploads_per_user`: the most uploads one
    /// user sends through the extension at once.
    pub uploads_per_user: usize,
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
    /// `GET /v1/content`, with or without `?name=`.
    ContentList,
    /// `POST /v1/content`.
    ContentCreate,
    /// `GET /v1/content/{guid}`.
    ContentGet,
    /// `PATCH /v1/content/{guid}`.
    ContentUpdate,
    /// `GET /v1/content/{guid}/environment`.
    EnvironmentGet,
    /// `PATCH /v1/content/{guid}/environment`.
    EnvironmentUpdate,
    /// `POST /v1/content/{guid}/bundles`.
    BundleUpload,
    /// `POST /v1/content/{guid}/deploy`.
    Deploy,
    /// `GET /v1/tasks/{id}`.
    Task,
    /// `GET /applications`: R's lookup of a name.
    ApplicationsList,
    /// `GET /applications/{id}`.
    ApplicationsGet,
    /// `/content/{guid}/…` on the Hub host, outside the prefix.
    ContentCheck,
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
            Known::ContentList => "v1_content_list",
            Known::ContentCreate => "v1_content_create",
            Known::ContentGet => "v1_content_get",
            Known::ContentUpdate => "v1_content_update",
            Known::EnvironmentGet => "v1_content_environment_get",
            Known::EnvironmentUpdate => "v1_content_environment_update",
            Known::BundleUpload => "v1_content_bundles_upload",
            Known::Deploy => "v1_content_deploy",
            Known::Task => "v1_tasks",
            Known::ApplicationsList => "applications_list",
            Known::ApplicationsGet => "applications_get",
            Known::ContentCheck => "content_check",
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
    if check::guid_of(path).is_some() {
        return Known::ContentCheck;
    }
    let Some(segs) = segments(path) else {
        return Known::Other;
    };
    let get = *method == Method::GET;
    let post = *method == Method::POST;
    let patch = *method == Method::PATCH;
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
        (["v1", "content"], _) if get => Known::ContentList,
        (["v1", "content"], _) if post => Known::ContentCreate,
        (["v1", "content", _], _) if get => Known::ContentGet,
        (["v1", "content", _], _) if patch => Known::ContentUpdate,
        (["v1", "content", _, "environment"], _) if get => Known::EnvironmentGet,
        (["v1", "content", _, "environment"], _) if patch => Known::EnvironmentUpdate,
        (["v1", "content", _, "bundles"], _) if post => Known::BundleUpload,
        (["v1", "content", _, "deploy"], _) if post => Known::Deploy,
        (["v1", "tasks", _], _) if get => Known::Task,
        (["applications"], _) if get => Known::ApplicationsList,
        (["applications", _], _) if get => Known::ApplicationsGet,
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
    uploads: Arc<PerUser>,
    polls: Arc<PerUser>,
}

/// The routes of the extension, to be mounted on the Hub host. Every
/// request under [`PREFIX`] is answered here.
pub fn routes(api: Arc<dyn InnerApi>, info: ServerInfo) -> Router {
    let shared = Shared {
        api,
        uploads: Arc::new(PerUser::new(info.uploads_per_user.max(1))),
        info: Arc::new(info),
        polls: Arc::new(PerUser::new(tasks::MAX_POLLS_PER_USER)),
    };
    Router::new()
        .route(PREFIX, any(handle))
        .route(&format!("{PREFIX}/"), any(handle))
        .route(&format!("{PREFIX}/{{*rest}}"), any(handle))
        .route(&format!("{}/{{*rest}}", check::PREFIX), any(handle))
        .with_state(shared)
}

async fn handle(State(shared): State<Shared>, request: Request) -> Response {
    // The parts may be held across the inner calls; the body is read only
    // by the requests that take one, after the key was read.
    let (parts, body) = request.into_parts();
    let known = classify(&parts.method, parts.uri.path());
    match answer(&shared, known, &parts, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

fn ok(value: &serde_json::Value) -> Response {
    json(StatusCode::OK, value)
}

/// The body of a request, at most `limit` bytes.
async fn read_body(body: Body, limit: usize) -> Result<Vec<u8>, ConnectError> {
    axum::body::to_bytes(body, limit)
        .await
        .map(|b| b.to_vec())
        .map_err(|_| {
            ConnectError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                CODE_OTHER,
                format!("request.too_large: The body of this request has at most {limit} bytes."),
            )
        })
}

/// The first value of `key` in a query, decoded.
pub(crate) fn query_param(query: Option<&str>, key: &str) -> Result<Option<String>, ConnectError> {
    for pair in query.unwrap_or_default().split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if legacy::decode(k).as_deref() == Some(key) {
            return legacy::decode(v)
                .map(Some)
                .ok_or_else(|| content::invalid("The query could not be read."));
        }
    }
    Ok(None)
}

/// The segment of the path at `index` under the prefix.
fn segment(request: &axum::http::request::Parts, index: usize) -> String {
    segments(request.uri.path())
        .and_then(|s| s.get(index).map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

async fn answer(
    shared: &Shared,
    known: Known,
    request: &axum::http::request::Parts,
    body: Body,
) -> Result<Response, ConnectError> {
    let headers = &request.headers;
    let info = shared.info.as_ref();
    match known {
        // No key needed; a key, a wrong key or `X-Auth-Token` is ignored.
        Known::ServerSettings => return Ok(ok(&settings::server_settings(&shared.info))),
        // Without a key, a redirect made without a lookup; a malformed
        // guid is the not-found form.
        Known::ContentCheck => {
            let id = match check::before_lookup(&request.method, request.uri.path(), headers)? {
                Ok(id) => id,
                Err(redirect) => return Ok(redirect),
            };
            let key = auth::key(headers)?;
            let caller = Caller {
                api: shared.api.as_ref(),
                outer: &request.extensions,
                key: &key,
            };
            return check::with_key(&caller, id).await;
        }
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
        Known::ContentList => {
            let name = query_param(request.uri.query(), "name")?;
            Ok(ok(&content::list(&caller, info, name.as_deref()).await?))
        }
        Known::ContentCreate => {
            let body = read_body(body, content::MAX_BODY_BYTES).await?;
            Ok(ok(&content::create(&caller, info, &body).await?))
        }
        Known::ContentGet => Ok(ok(&content::get(&caller, info, &segment(request, 2)).await?)),
        Known::ContentUpdate => {
            let body = read_body(body, content::MAX_BODY_BYTES).await?;
            let guid = segment(request, 2);
            Ok(ok(&content::update(&caller, info, &guid, &body).await?))
        }
        Known::EnvironmentGet => Ok(ok(&environment::get(&caller, &segment(request, 2)).await?)),
        Known::EnvironmentUpdate => {
            let body = read_body(body, environment::MAX_BODY_BYTES).await?;
            let guid = segment(request, 2);
            Ok(ok(&environment::update(&caller, &guid, &body).await?))
        }
        Known::BundleUpload => {
            let guid = segment(request, 2);
            let answer = bundles::upload(&caller, &shared.uploads, &guid, headers, body).await?;
            Ok(ok(&answer))
        }
        Known::Deploy => {
            let guid = segment(request, 2);
            let body = read_body(body, deploy::MAX_BODY_BYTES).await?;
            Ok(json(
                StatusCode::ACCEPTED,
                &deploy::deploy(&caller, &guid, &body).await?,
            ))
        }
        Known::Task => {
            let id = segment(request, 2);
            Ok(ok(&tasks::get(
                &caller,
                &shared.polls,
                info,
                &id,
                request.uri.query(),
            )
            .await?))
        }
        Known::ApplicationsList => Ok(ok(&legacy::list(&caller, request.uri.query()).await?)),
        Known::ApplicationsGet => Ok(ok(&legacy::get(&caller, &segment(request, 1)).await?)),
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
            (&get, "/__api__/v1/content", "v1_content_list"),
            (&post, "/__api__/v1/content", "v1_content_create"),
            (&get, "/__api__/v1/content/abc", "v1_content_get"),
            (
                &Method::PATCH,
                "/__api__/v1/content/abc",
                "v1_content_update",
            ),
            (
                &get,
                "/__api__/v1/content/abc/environment",
                "v1_content_environment_get",
            ),
            (
                &Method::PATCH,
                "/__api__/v1/content/abc/environment",
                "v1_content_environment_update",
            ),
            (&Method::PUT, "/__api__/v1/content/abc/environment", "other"),
            (&get, "/__api__/applications", "applications_list"),
            (
                &post,
                "/__api__/v1/content/abc/bundles",
                "v1_content_bundles_upload",
            ),
            (&get, "/__api__/v1/content/abc/bundles", "other"),
            (&post, "/__api__/v1/content/abc/deploy", "v1_content_deploy"),
            (&get, "/__api__/v1/tasks/abc", "v1_tasks"),
            (&post, "/__api__/v1/tasks/abc", "other"),
            (&get, "/__api__/applications/9", "applications_get"),
            (&get, "/content/abc/", "content_check"),
            (&get, "/content/abc/_bundle2/x", "content_check"),
            (&get, "/contentx/abc", "other"),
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
