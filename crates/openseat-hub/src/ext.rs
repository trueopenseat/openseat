//! The extensions of the Hub host: the Posit Connect extension's routes
//! under `/__api__`, the client they act through, and the list of routes
//! that client may reach (stage 3b §1, §7 "Inner routes").
//!
//! The extension holds no store, no authentication and no other part of
//! the Hub: it sends requests to the Hub's API with the caller's token
//! (C2). Each such request carries an [`InnerMark`], which only
//! [`InnerClient`] makes, and the Hub admits a marked request only to the
//! routes of [`INNER_ROUTES`], whatever its token.

use crate::api::{Ctx, error_response};
use crate::state::App;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{self, Response};
use axum::middleware::Next;
#[cfg(feature = "connect")]
use openseat_ext_connect::{InnerApi, InnerFuture, ServerInfo};
use openseat_types::api::{self as types, Route};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{TokenId, UserId};
use openseat_types::{Error, ErrorCode};
use std::sync::{Arc, Mutex};
#[cfg(feature = "connect")]
use tower::ServiceExt;

/// The name of the Posit Connect extension, in its audit records.
pub const CONNECT: &str = "connect";

/// Who an inner request's token belongs to, and the token's id.
pub type InnerCaller = Arc<Mutex<Option<(UserId, Option<TokenId>)>>>;

/// The mark of a request an extension sends to the Hub's API. The
/// extension's crate has no way to make it.
#[derive(Clone, Debug)]
pub struct InnerMark {
    /// The extension's name.
    pub extension: &'static str,
    /// Filled in when the request's token is taken, for its audit record.
    pub caller: InnerCaller,
}

/// The routes a marked request may reach (§7, "Inner routes").
pub const INNER_ROUTES: [Route; 11] = [
    types::users::ME,
    types::interpreters::LIST,
    types::spaces::LIST,
    types::spaces::CREATE,
    types::spaces::UPDATE,
    types::secrets::LIST,
    types::secrets::BATCH,
    types::foreign_bundles::UPLOAD,
    types::deployments::CREATE,
    types::deployments::GET,
    types::deployments::LOG,
];

/// Whether `path` is of the template `template`: the same segments, where
/// a `{…}` segment of the template is any one non-empty segment.
fn matches(template: &str, path: &str) -> bool {
    let mut t = template.split('/');
    let mut p = path.split('/');
    loop {
        match (t.next(), p.next()) {
            (None, None) => return true,
            (Some(t), Some(p)) => {
                let any = t.starts_with('{') && t.ends_with('}');
                if !(if any { !p.is_empty() } else { t == p }) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// The inner route a request is of, if any.
pub fn inner_route(method: &http::Method, path: &str) -> Option<&'static Route> {
    INNER_ROUTES
        .iter()
        .find(|r| r.method.as_str() == method.as_str() && matches(r.path, path))
}

/// The query keys a marked request may give to each inner route: those
/// the extension sends, and no other (§7, "Inner routes").
fn inner_query_keys(route: &Route) -> &'static [&'static str] {
    if *route == types::spaces::LIST {
        &[
            "limit",
            "after",
            "owner",
            "role",
            "external",
            "external_name",
            "external_id",
            "id",
            // A task's space, found by the name its deployment gives.
            "name",
        ]
    } else if *route == types::secrets::LIST {
        &["limit", "after"]
    } else if *route == types::foreign_bundles::UPLOAD {
        &["format"]
    } else if *route == types::deployments::LOG {
        &["follow"]
    } else {
        &[]
    }
}

/// Whether a marked request's path and query are of the form the
/// extension makes: no `.` or `..` segment, no encoded slash, backslash,
/// dot or `%` in the path, and only the query keys of
/// [`inner_query_keys`], each once.
fn inner_form_ok(route: &Route, uri: &http::Uri) -> bool {
    let path = uri.path();
    let lower = path.to_ascii_lowercase();
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
        || ["%2f", "%5c", "%25", "%2e"]
            .iter()
            .any(|e| lower.contains(e))
    {
        return false;
    }
    let allowed = inner_query_keys(route);
    let mut seen = Vec::new();
    for pair in uri.query().unwrap_or_default().split('&') {
        if pair.is_empty() {
            continue;
        }
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        if !allowed.contains(&key) || seen.contains(&key) {
            return false;
        }
        seen.push(key);
    }
    true
}

/// The inner route a marked request is of, if its path and query are of
/// the extension's form.
pub fn admitted_route(method: &http::Method, uri: &http::Uri) -> Option<&'static Route> {
    inner_route(method, uri.path()).filter(|r| inner_form_ok(r, uri))
}

/// The gate of the Hub's API: a marked request reaches only the inner
/// routes; any other is `403` `auth.forbidden`. A marked request whose
/// caller was resolved, and one the gate refused, leaves an audit record
/// with the extension, the operation, the client's address, the request
/// id and the token's id.
pub async fn gate(State(app): State<Arc<App>>, request: Request, next: Next) -> Response<Body> {
    let Some(mark) = request.extensions().get::<InnerMark>().cloned() else {
        return next.run(request).await;
    };
    let ctx = request.extensions().get::<Ctx>().cloned();
    let method = request.method().clone();
    let route = admitted_route(&method, request.uri());
    let response = match route {
        Some(_) => next.run(request).await,
        None => error_response(
            Error::new(
                ErrorCode::AuthForbidden,
                "An extension may not make this request of the Hub's API.",
            )
            .into(),
            None,
        ),
    };
    let caller = mark.caller.lock().map(|c| *c).unwrap_or(None);
    // A request whose token resolved to nobody, a wrong or expired key, is
    // counted in the extension's metric only: recording each would let
    // anyone fill the event log.
    if caller.is_none() && route.is_some() {
        return response;
    }
    let operation = match route {
        Some(r) => format!("{} {}", r.method, r.path),
        None => format!("{method} (not an inner route)"),
    };
    let mut event =
        Event::new("extension.request", crate::state::now_ms()).detail(serde_json::json!({
            "extension": mark.extension,
            "operation": operation,
            "status": response.status().as_u16(),
            "token": caller.and_then(|(_, t)| t).map(|t| t.to_string()),
            "request_id": ctx.as_ref().map(|c| c.request_id.clone()),
        }));
    match caller {
        Some((user, _)) => event = event.actor(user, ctx.as_ref().map(|c| c.client)),
        None => event.source_addr = ctx.as_ref().map(|c| c.client),
    }
    app.events.record(event);
    response
}

/// The Hub's API inside the process, as the extension's routes see it.
#[cfg(feature = "connect")]
pub struct InnerClient {
    router: Router,
    extension: &'static str,
}

#[cfg(feature = "connect")]
impl InnerClient {
    /// The client of the extension `extension` over the Hub's `router`.
    pub fn new(router: Router, extension: &'static str) -> Self {
        Self { router, extension }
    }
}

#[cfg(feature = "connect")]
impl InnerApi for InnerClient {
    fn call<'a>(
        &'a self,
        outer: &'a http::Extensions,
        mut request: Request<Body>,
    ) -> InnerFuture<'a> {
        Box::pin(async move {
            // The publisher's address and the request id, so that limits
            // and audit records name them and not the Hub.
            if let Some(ctx) = outer.get::<Ctx>() {
                request.extensions_mut().insert(ctx.clone());
            }
            request.extensions_mut().insert(InnerMark {
                extension: self.extension,
                caller: Arc::default(),
            });
            match self.router.clone().oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            }
        })
    }
}

/// The Hub host's router with the extensions the configuration turns on.
/// `api` is the Hub's API and pages, with the gate.
pub fn mount(app: &App, api: Router) -> Router {
    if !app.config.extensions.connect.enabled {
        return api;
    }
    mount_connect(app, api)
}

/// Without the extension in this build there is nothing to mount; start-up
/// refuses a configuration that turns it on (`config::extension_problem`).
#[cfg(not(feature = "connect"))]
fn mount_connect(_app: &App, api: Router) -> Router {
    api
}

/// The Posit Connect extension's routes, beside the Hub's.
#[cfg(feature = "connect")]
fn mount_connect(app: &App, api: Router) -> Router {
    let client = Arc::new(InnerClient::new(api.clone(), CONNECT));
    let info = ServerInfo {
        hub_version: env!("CARGO_PKG_VERSION").to_owned(),
        public_spaces: true,
        hub_origin: crate::config::hub_origin(&app.config),
        uploads_per_user: usize::try_from(app.config.limits.uploads_per_user).unwrap_or(usize::MAX),
    };
    let metrics = app.metrics.clone();
    let connect = openseat_ext_connect::routes(client, info).layer(axum::middleware::from_fn(
        move |request: Request, next: Next| {
            let metrics = metrics.clone();
            async move {
                let label =
                    openseat_ext_connect::route_label(request.method(), request.uri().path());
                let response = next.run(request).await;
                if let Some(metrics) = &metrics {
                    metrics.connect_request(label, response.status().as_u16());
                }
                response
            }
        },
    ));
    api.merge(connect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_inner_routes_are_admitted() {
        let get = http::Method::GET;
        let post = http::Method::POST;
        assert!(inner_route(&get, "/api/v1/users/me").is_some());
        assert!(inner_route(&get, "/api/v1/deployments/abc/log").is_some());
        assert!(inner_route(&post, "/api/v1/spaces/s1/foreign-bundles").is_some());
        assert!(inner_route(&http::Method::PATCH, "/api/v1/spaces/s1").is_some());
        for (method, path) in [
            (get.clone(), "/api/v1/tokens"),
            (post.clone(), "/api/v1/tokens"),
            (post.clone(), "/api/v1/spaces/s1/runs"),
            (http::Method::PUT, "/api/v1/spaces/s1/access"),
            (http::Method::DELETE, "/api/v1/spaces/s1"),
            (get.clone(), "/api/v1/spaces/s1"),
            (get.clone(), "/api/v1/users/me/"),
            (get.clone(), "/api/v1/spaces//secrets"),
            (get.clone(), "/api/v1/users"),
            (get.clone(), "/auth/account"),
            (get, "/api/v1/deployments/a/log/x"),
        ] {
            assert!(inner_route(&method, path).is_none(), "{method} {path}");
        }
    }

    #[test]
    fn a_marked_request_gives_only_the_query_keys_and_paths_the_extension_makes() {
        let get = http::Method::GET;
        let uri = |u: &str| u.parse::<http::Uri>().unwrap();
        for ok in [
            "/api/v1/spaces?owner=me&external=true&external_name=a%20b&limit=200",
            "/api/v1/spaces?id=0193a5b0-0000-7000-8000-000000000010&role=collaborator",
            "/api/v1/spaces?name=demo&role=collaborator&external=true",
            "/api/v1/spaces/demo/secrets?limit=200&after=X",
            "/api/v1/users/me",
        ] {
            assert!(admitted_route(&get, &uri(ok)).is_some(), "{ok}");
        }
        for bad in [
            "/api/v1/spaces?name=x&name=y",
            "/api/v1/spaces?q=demo",
            "/api/v1/spaces?owner=me&owner=bob",
            "/api/v1/spaces?type=shiny-r",
            "/api/v1/users/me?x=1",
            "/api/v1/spaces/demo%2F..%2Fx/secrets",
            "/api/v1/spaces/../secrets",
            "/api/v1/spaces/%2e%2e/secrets",
            "/api/v1/spaces/demo/secrets?force=true",
        ] {
            assert!(admitted_route(&get, &uri(bad)).is_none(), "{bad}");
        }
        assert!(
            admitted_route(
                &http::Method::POST,
                &uri("/api/v1/spaces/demo/foreign-bundles?format=connect")
            )
            .is_some()
        );
    }
}
