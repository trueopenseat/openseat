//! The HTTP API of the Hub host: one module per group of routes, and what
//! they share. Every route of `openseat_types::api::ROUTES` is mounted in
//! [`router`].

pub mod access;
pub mod addresses;
pub mod admin;
pub mod attachments;
pub mod auth;
pub mod backends;
pub mod bundles;
pub mod caches;
pub mod changes;
pub mod content_types;
pub mod deployments;
pub mod device;
pub mod follow;
pub mod foreign_bundles;
pub mod galaxies;
pub mod galaxy_spaces;
pub mod groups;
pub mod identities;
pub mod images;
pub mod instances;
pub mod integrations;
pub mod interpreters;
pub mod logs;
pub mod mail;
pub mod meta;
pub mod nodes;
pub mod notify;
pub mod operator_types;
#[cfg(test)]
mod oracle;
pub mod rebuilds;
pub mod reviews;
pub mod roles;
#[cfg(test)]
mod route_scan;
pub mod route_table;
pub mod runs;
pub mod schedules;
pub mod secrets;
pub mod sources;
pub mod spaces;
pub mod sse;
pub mod status_reads;
pub mod tokens;
pub mod uploads;
pub mod users;
pub mod variants;
pub mod versions;
pub mod volumes;

use crate::state::App;
use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodFilter, MethodRouter, on};
use bytes::Bytes;
use openseat_auth::Principal;
use openseat_auth::session::CookieKind;
use openseat_store::model::{Owner, Space};
use openseat_store::repo::{SpaceRepo, StoreError, UserRepo};
use openseat_types::api::{self as types, ErrorBody, Method, Page, Route};
use openseat_types::galaxies::{OwnerKind, owner_text};
use openseat_types::id::UserId;
use openseat_types::{Error, ErrorCode};
pub use route_table::check::Granted;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::net::IpAddr;
use std::sync::Arc;

/// What the listener worked out about a request before it is handled.
#[derive(Clone, Debug)]
pub struct Ctx {
    pub request_id: String,
    /// The client's address: the peer, or what a trusted proxy reports.
    pub client: IpAddr,
    /// Whether the client reached the Hub over HTTPS.
    pub https: bool,
}

/// Set by the listener on every request of the Hub host: whether it came
/// over plain HTTP straight from this machine to a Hub that serves this
/// machine alone (`listener::straight_from_here`).
#[derive(Clone, Copy, Debug, Default)]
pub struct StraightFromHere(pub bool);

/// How a request that may carry a host password reached the Hub.
pub struct HostTransport(pub openseat_auth::pam::Transport);

impl<S: Sync> FromRequestParts<S> for HostTransport {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(transport_of(parts)))
    }
}

/// How the request reached the Hub, for the rule that a host password
/// never crosses the network in clear.
pub fn transport_of(parts: &Parts) -> openseat_auth::pam::Transport {
    use openseat_auth::pam::Transport;
    let here = parts
        .extensions
        .get::<StraightFromHere>()
        .copied()
        .unwrap_or_default();
    if ctx_of(parts).https {
        Transport::Https
    } else if here.0 {
        Transport::Local
    } else {
        Transport::Plain
    }
}

/// An error of the API. It becomes the flat error body with the status of
/// its code; the listener adds the request id.
#[derive(Debug)]
pub struct ApiError(pub Box<ErrorBody>);

pub type ApiResult<T> = Result<T, ApiError>;

/// Marks a response as an error whose body the listener completes.
#[derive(Clone, Debug)]
pub struct ErrorMark(pub Box<ErrorBody>);

/// Marks the answer to a request no route matched.
#[derive(Clone, Copy, Debug)]
pub struct Unrouted;

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        Self(Box::new(e.into()))
    }
}

impl From<ErrorBody> for ApiError {
    fn from(e: ErrorBody) -> Self {
        Self(Box::new(e))
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        Error::from(e).into()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        error_response(*self.0, None)
    }
}

/// The response of an error. `status` replaces the status of the code,
/// for the few answers that have a status of their own (`405`, `421`).
pub fn error_response(body: ErrorBody, status: Option<StatusCode>) -> Response {
    let status = status
        .or_else(|| StatusCode::from_u16(body.http_status()).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = json_response(status, &body);
    // Sign-in names the wait `retry_after_seconds`; other answers
    // `retry_after_s`.
    if let Some(seconds) = body
        .detail
        .as_ref()
        .and_then(|d| {
            d.get("retry_after_seconds")
                .or_else(|| d.get("retry_after_s"))
        })
        .and_then(serde_json::Value::as_u64)
        && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response.extensions_mut().insert(ErrorMark(Box::new(body)));
    response
}

pub fn json_response(status: StatusCode, value: &impl Serialize) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

pub fn ok(value: &impl Serialize) -> Response {
    json_response(StatusCode::OK, value)
}

pub fn created(value: &impl Serialize) -> Response {
    json_response(StatusCode::CREATED, value)
}

pub fn accepted(value: &impl Serialize) -> Response {
    json_response(StatusCode::ACCEPTED, value)
}

pub fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

pub fn invalid(message: impl Into<String>) -> ApiError {
    Error::new(ErrorCode::RequestInvalid, message).into()
}

pub fn not_found(what: &str) -> ApiError {
    Error::new(
        ErrorCode::RequestNotFound,
        format!("There is no {what}, or you may not see it."),
    )
    .into()
}

/// The error of a body that names a role this Hub does not know: `of` is
/// `"server"` or `"space"`.
pub fn unknown_role_error(of: &'static str) -> Error {
    let words = if of == "server" {
        "A server role is `viewer`, `publisher` or `admin`."
    } else {
        "A space role is `viewer`, `collaborator` or `owner`."
    };
    Error::new(
        ErrorCode::RoleNotFound,
        format!("This Hub knows no such {of} role. {words}"),
    )
}

pub fn unknown_role(of: &'static str) -> ApiError {
    unknown_role_error(of).into()
}

pub fn forbidden(message: impl Into<String>) -> ApiError {
    Error::new(ErrorCode::AuthForbidden, message).into()
}

/// Who makes the request: the principal of its token.
#[derive(Clone)]
pub struct Caller {
    pub p: Principal,
    pub ctx: Ctx,
    /// The token the request came with, for a stream that outlives the
    /// request to check again. It goes nowhere else.
    token: String,
    /// Whether the request is an extension's (`crate::ext::InnerMark`).
    inner: bool,
    /// The row of the route table the request is of, and whether its check
    /// was made.
    row: &'static route_table::Row,
    mark: route_table::check::RowMark,
}

/// What it takes to authenticate a caller again, later, as its request
/// was: for a stream that outlives the request.
pub struct Again {
    token: String,
    inner: bool,
    client: IpAddr,
    /// When the dashboard's token the request came with had been replaced
    /// already, if it had (DB-27 (2)).
    opened_replaced: Option<openseat_store::model::Millis>,
}

impl Again {
    /// The check of a stream that was opened with the bearer `token`, for
    /// a test of the Hub (a stream is not opened by hand).
    #[doc(hidden)]
    pub fn for_token(token: &str) -> Again {
        Again {
            token: token.to_owned(),
            inner: false,
            client: IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            opened_replaced: None,
        }
    }

    pub async fn run(&self, app: &App) -> openseat_types::Result<Principal> {
        if self.inner {
            app.auth
                .authenticate_key(&self.token, true, Some(self.client))
                .await
        } else {
            let p = app
                .auth
                .authenticate_bearer_again(&self.token, Some(self.client), self.opened_replaced)
                .await?;
            if p.is_dashboard() {
                refuse_with_dashboard_off(app)
                    .map_err(|e| openseat_types::Error::new(e.0.code, e.0.message))?;
            }
            Ok(p)
        }
    }
}

impl Caller {
    /// A caller that is the person themselves, by their session, for what
    /// the Hub does for them after they agreed to it on a page of its own.
    /// It is checked as the route is: the row of `route` names what it needs.
    pub(crate) fn of_person(app: &App, p: Principal, ctx: Ctx, route: &Route) -> ApiResult<Self> {
        route_table::check::of_person(&app.config.galaxies, p, ctx, route)
    }

    pub fn again_later(&self) -> Again {
        Again {
            token: self.token.clone(),
            inner: self.inner,
            client: self.ctx.client,
            opened_replaced: self.p.dashboard.and_then(|d| d.replaced_at),
        }
    }

    pub fn user_id(&self) -> UserId {
        self.p.user.id
    }
}

/// What the deployer is told of a request that puts a version of the space
/// into service: what its credential may do there, and where it came from.
/// Every [`openseat_deploy::Asked`] of the Hub is made here. What the
/// account may do is asked besides, by the checks of
/// `crate::safeguards::connect_deployer`.
///
/// `space` is the row the caller was allowed on: the deployer does nothing
/// under another owner than its.
pub fn asked(caller: &Caller, space: &openseat_store::model::Space) -> openseat_deploy::Asked {
    openseat_deploy::Asked {
        deploys_binary: deploys_binary(caller, &space.name),
        // What the project file's visibility gives, only a credential that
        // may give it (AC-18).
        sets_visibility: caller.p.may_set_who_opens(&space.name),
        client: Some(caller.ctx.client),
        owner: Some(space.owner),
        // A person by a session, or by the token of `openseat login`. A token
        // made for a program names nobody, whoever made it: what it builds is
        // not for the builds of that person (C3).
        person: person_of(&caller.p),
        clean_build: false,
    }
}

fn person_of(p: &Principal) -> Option<UserId> {
    let in_person = p.session.is_some() || p.dashboard.is_some() || p.login_token;
    in_person.then_some(p.user.id)
}

/// Whether the credential covers `space.deploy_binary` in the space: only
/// such a one puts an uploaded program into service (RS-38).
pub fn deploys_binary(caller: &Caller, space: &openseat_types::id::SpaceName) -> bool {
    caller
        .p
        .grant()
        .covers(Some(space))
        .contains(openseat_types::permissions::Perm::SpaceDeployBinary)
}

pub fn ctx_of(parts: &Parts) -> Ctx {
    parts.extensions.get::<Ctx>().cloned().unwrap_or(Ctx {
        request_id: String::new(),
        client: IpAddr::from([127, 0, 0, 1]),
        https: false,
    })
}

/// The token of an `Authorization: Bearer` header.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()).then(|| token.trim())
}

/// The value of the sign-in session cookie. For the pages of the Hub host
/// only: the API does not take it.
pub fn session_cookie<'a>(app: &App, headers: &'a HeaderMap, https: bool) -> Option<&'a str> {
    cookie_value(app, headers, CookieKind::Session, https)
}

/// The value of one of the Hub's cookies in a request.
pub fn cookie_value<'a>(
    app: &App,
    headers: &'a HeaderMap,
    kind: CookieKind,
    https: bool,
) -> Option<&'a str> {
    let cookies = app.auth.cookies();
    // Cookies may come in several headers; a value sent twice is refused.
    let mut found = None;
    for value in headers.get_all(header::COOKIE) {
        if let Some(value) = value
            .to_str()
            .ok()
            .and_then(|text| cookies.read(text, kind, https))
        {
            if found.is_some() {
                return None;
            }
            found = Some(value);
        }
    }
    found
}

/// Authenticates a request of the API, by the token in its
/// `Authorization` header and by nothing else.
///
/// The session cookie is not accepted here (core §10). A browser attaches
/// it to any request it is made to send, and a session carries no scopes:
/// it is for the Hub's pages, which do what the signed-in user asks for in
/// a form, and for opening spaces.
pub async fn authenticate(app: &App, headers: &HeaderMap, ctx: &Ctx) -> ApiResult<Principal> {
    Ok(authenticated(app, headers, ctx).await?.0)
}

async fn authenticated<'a>(
    app: &App,
    headers: &'a HeaderMap,
    ctx: &Ctx,
) -> ApiResult<(Principal, &'a str)> {
    let Some(token) = bearer(headers) else {
        return Err(Error::new(
            ErrorCode::AuthInvalidCredentials,
            "The request carries no token. The API takes a token in the `Authorization` header \
             and nothing else; sign in with `openseat login`.",
        )
        .into());
    };
    let p = app
        .auth
        .authenticate_bearer(token, Some(ctx.client))
        .await?;
    Ok((p, token))
}

/// The same for a request of an extension (`crate::ext`): its token may
/// also be of Posit Connect's form, which no other request may carry.
async fn authenticated_inner<'a>(
    app: &App,
    headers: &'a HeaderMap,
    ctx: &Ctx,
) -> ApiResult<(Principal, &'a str)> {
    let Some(token) = bearer(headers) else {
        return Err(Error::new(
            ErrorCode::AuthInvalidCredentials,
            "The request carries no token.",
        )
        .into());
    };
    let p = app
        .auth
        .authenticate_key(token, true, Some(ctx.client))
        .await?;
    Ok((p, token))
}

impl FromRequestParts<Arc<App>> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> ApiResult<Self> {
        let ctx = ctx_of(parts);
        let inner = parts.extensions.get::<crate::ext::InnerMark>().is_some();
        let (p, token) = match parts.extensions.get::<crate::ext::InnerMark>() {
            Some(mark) => {
                let found = authenticated_inner(app, &parts.headers, &ctx).await?;
                if let Ok(mut caller) = mark.caller.lock() {
                    *caller = Some((found.0.user.id, found.0.token));
                }
                found
            }
            None => authenticated(app, &parts.headers, &ctx).await?,
        };
        let mut p = p;
        let Some(mark) = parts
            .extensions
            .get::<route_table::check::RowMark>()
            .cloned()
        else {
            return Err(route_table::check::unchecked(
                "This route has no row in the route table, so it is refused.",
            ));
        };
        if p.is_dashboard() {
            refuse_with_dashboard_off(app)?;
        }
        route_table::check::refuse_turned_off(&app.config.galaxies, mark.row)?;
        if p.is_dashboard() {
            p.scopes = Some(route_table::check::dashboard_scopes(
                &p,
                mark.row,
                app.auth.now(),
            )?);
        }
        let token = token.to_owned();
        let caller = Caller {
            p,
            ctx,
            token,
            inner,
            row: mark.row,
            mark,
        };
        caller.check_head()?;
        Ok(caller)
    }
}

/// With `dashboard.enabled` off no token of the dashboard is made, renewed
/// or accepted (DB-25 (4)): one that is left from before is as good as
/// none.
pub(crate) fn refuse_with_dashboard_off(app: &App) -> ApiResult<()> {
    if crate::dashboard::origin(&app.config).is_none() {
        return Err(Error::new(
            ErrorCode::AuthInvalidCredentials,
            "This Hub has no dashboard, so the token of one is not valid.",
        )
        .into());
    }
    Ok(())
}

/// A JSON request body. An empty body reads as `{}`.
pub struct Json<T>(pub T);

/// The most bytes of a JSON body, except where a route allows more.
const MAX_JSON_BYTES: usize = 1024 * 1024;

impl<T: DeserializeOwned> FromRequest<Arc<App>> for Json<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, app: &Arc<App>) -> ApiResult<Self> {
        let bytes = Bytes::from_request(request, app).await.map_err(|e| {
            if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                invalid("The request body is larger than this request may be.")
            } else {
                invalid("The request body could not be read.")
            }
        })?;
        parse_json(&bytes).map(Json)
    }
}

pub fn parse_json<T: DeserializeOwned>(bytes: &[u8]) -> ApiResult<T> {
    let bytes = if bytes.iter().all(u8::is_ascii_whitespace) {
        b"{}"
    } else {
        bytes
    };
    // Neither database stores U+0000 in text (C39): refused in any text of
    // the body, before anything reads it.
    if openseat_types::text::json_holds_nul(bytes) {
        return Err(invalid(
            "The request body holds the character U+0000 (NUL) in a text, which the Hub does not \
             store. Remove it.",
        ));
    }
    serde_json::from_slice(bytes).map_err(|e| {
        invalid(format!(
            "The request body is not what this request takes: {e}."
        ))
    })
}

/// The query of a request.
pub struct Query<T>(pub T);

impl<T: DeserializeOwned + Send> FromRequestParts<Arc<App>> for Query<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &Arc<App>) -> ApiResult<Self> {
        axum::extract::Query::<T>::try_from_uri(&parts.uri)
            .map(|q| Query(q.0))
            .map_err(|e| invalid(format!("The query is not what this request takes: {e}.")))
    }
}

/// The revision in `If-Match`. A route that takes it refuses a request
/// without it: an update must say what it read.
pub struct IfMatch(pub i64);

impl FromRequestParts<Arc<App>> for IfMatch {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &Arc<App>) -> ApiResult<Self> {
        let value = parts
            .headers
            .get(types::IF_MATCH)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                invalid(
                    "This update needs an `If-Match` header with the `revision` you read, so \
                     that it cannot undo someone else's change.",
                )
            })?;
        types::parse_if_match(value)
            .map(IfMatch)
            .ok_or_else(|| invalid("`If-Match` must be the `revision` of the resource, a number."))
    }
}

/// One page of `items`, which are in the order of the list. `after` is the
/// key of the last item of the page before.
pub fn page<T>(
    items: Vec<T>,
    key: impl Fn(&T) -> String,
    after: Option<&str>,
    limit: Option<u32>,
) -> ApiResult<Page<T>> {
    let limit = types::page_limit(limit) as usize;
    let start =
        match after {
            None => 0,
            Some(after) => items
                .iter()
                .position(|item| key(item) == after)
                .ok_or_else(|| {
                    invalid(
                        "`after` is not the `next` of a page of this list; start again without it.",
                    )
                })?
                + 1,
        };
    let mut rest: Vec<T> = items.into_iter().skip(start).collect();
    let more = rest.len() > limit;
    rest.truncate(limit);
    let next = if more { rest.last().map(&key) } else { None };
    Ok(Page { items: rest, next })
}

/// A user's name for display; empty for an account that was deleted.
pub async fn user_name(app: &App, id: UserId) -> String {
    match app.store.user(id).await {
        Ok(Some(user)) => user.name,
        _ => String::new(),
    }
}

/// What the API shows of an owner: the fields `owner`, `owner_kind` and
/// `galaxy`. An account is its name; a galaxy is `galaxy:<name>`, or
/// `galaxy:<id>` with no name in the third where none is stored; an owner
/// this release cannot read is empty.
pub(crate) async fn owner_out(
    app: &App,
    owner: Owner,
) -> ApiResult<(String, OwnerKind, Option<String>)> {
    let (text, galaxy) = match owner {
        Owner::User(id) => (user_name(app, id).await, None),
        Owner::Galaxy(id) => {
            let name = app.store.galaxy_name(id).await?;
            let shown = name.clone().unwrap_or_else(|| id.to_string());
            (owner_text(&shown), name)
        }
        Owner::Unknown => (String::new(), None),
    };
    Ok((text, owner.kind(), galaxy))
}

/// The refusal of what the account that owns a space does, where no account
/// owns it: of a space whose owner this release cannot read another node
/// serves it (galaxies, DL-4), and of a galaxy's nobody does it (GX-19).
pub(crate) fn changed_elsewhere(space: &Space) -> Error {
    match space.owner {
        Owner::Unknown => Error::new(
            ErrorCode::NodeSpaceElsewhere,
            format!(
                "Space `{}` has an owner that this node cannot read. A node of a newer release \
                 serves it and changes it. Try again when every node runs that release.",
                space.name
            ),
        ),
        Owner::Galaxy(_) | Owner::User(_) => Error::new(
            ErrorCode::SpaceGalaxyOwned,
            format!(
                "Space `{}` belongs to a galaxy, and only an account that owns a space does this.",
                space.name
            ),
        ),
    }
}

fn filter(method: Method) -> MethodFilter {
    match method {
        Method::Get => MethodFilter::GET,
        Method::Post => MethodFilter::POST,
        Method::Put => MethodFilter::PUT,
        Method::Patch => MethodFilter::PATCH,
        Method::Delete => MethodFilter::DELETE,
    }
}

/// A route with the check of its row before its handler (design `roles.md`,
/// §6). The layer is on the handlers of the methods that are mounted, so that
/// an answer of `405` for another method is the router's own.
fn checked(route: MethodRouter<Arc<App>>) -> MethodRouter<Arc<App>> {
    route.route_layer(axum::middleware::from_fn_with_state(
        route_table::table(),
        route_table::check::layer,
    ))
}

trait Mount {
    fn mount<H, T>(self, route: &Route, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static;
}

impl Mount for Router<Arc<App>> {
    fn mount<H, T>(self, route: &Route, handler: H) -> Self
    where
        H: axum::handler::Handler<T, Arc<App>>,
        T: 'static,
    {
        let method_router: MethodRouter<Arc<App>> = on(filter(route.method), handler);
        self.route(route.path, checked(method_router))
    }
}

async fn unrouted() -> Response {
    let mut response = error_response(
        Error::new(
            ErrorCode::RequestNotFound,
            "The Hub has nothing at this address. The API is under /api/v1.",
        )
        .into(),
        None,
    );
    response.extensions_mut().insert(Unrouted);
    response
}

/// The API and the pages of the Hub host.
pub fn router(app: Arc<App>) -> Router {
    use types::{
        access as t_access, addresses as t_addresses, admin as t_admin, auth as t_auth,
        bundles as t_bundles, caches as t_caches, changes as t_changes, content_types as t_types,
        deployments as t_deployments, device as t_device, foreign_bundles as t_foreign,
        galaxies as t_galaxies, groups as t_groups, hooks as t_hooks, hub_socket as t_hub,
        identities as t_identities, instances as t_instances, integrations as t_integrations,
        interpreters as t_interpreters, logs as t_logs, mail as t_mail, meta as t_meta,
        params as t_params, roles as t_roles, runs as t_runs, schedules as t_schedules,
        secrets as t_secrets, sources as t_sources, spaces as t_spaces, tokens as t_tokens,
        users as t_users, variants as t_variants, versions as t_versions,
    };
    let detect_limit = t_types::MAX_DETECT_CONTENT_BYTES * 2 + t_types::MAX_DETECT_FILES * 512;
    let api = Router::new()
        .mount(&t_meta::GET, meta::get)
        .mount(&t_auth::TOKEN, auth::token)
        .mount(&t_auth::PASSWORD, auth::password)
        .mount(&t_auth::DASHBOARD_TOKEN, auth::dashboard_token)
        .mount(&t_auth::DASHBOARD_RENEW, auth::dashboard_renew)
        .mount(&types::reviews::CREATE, reviews::create)
        .mount(&types::reviews::GET, reviews::get)
        .mount(&t_device::START, device::start)
        .mount(&t_device::TOKEN, device::token)
        .mount(&t_users::ME, users::me)
        .mount(&t_spaces::LIST, spaces::list)
        .mount(&t_spaces::CREATE, spaces::create)
        .mount(&t_spaces::GET, spaces::get)
        .mount(&t_spaces::UPDATE, spaces::update)
        .mount(&t_spaces::DELETE, spaces::delete)
        .mount(&t_params::GET, spaces::params)
        .mount(&t_variants::LIST, variants::list)
        .mount(&t_bundles::UPLOAD, bundles::upload)
        .mount(&t_deployments::CREATE, deployments::create)
        .mount(&t_deployments::LIST, deployments::list)
        .mount(&t_deployments::GET, deployments::get)
        .mount(&t_deployments::CANCEL, deployments::cancel)
        .mount(&t_deployments::LOG, deployments::log)
        .mount(&t_versions::LIST, versions::list)
        .mount(&t_versions::ACTIVATE, versions::activate)
        .mount(&t_changes::GET, changes::get)
        .mount(&t_runs::CREATE, runs::create)
        .mount(&t_runs::LIST, runs::list)
        .mount(&t_runs::GET, runs::get)
        .mount(&t_runs::CANCEL, runs::cancel)
        .mount(&t_runs::LOG, runs::log)
        .mount(&t_runs::OUTPUTS, runs::outputs)
        .mount(&t_schedules::GET, schedules::get)
        .mount(&t_schedules::PUT, schedules::put)
        .mount(&t_schedules::DELETE, schedules::delete)
        .mount(&t_schedules::PAUSE, schedules::pause)
        .mount(&t_schedules::RESUME, schedules::resume)
        .mount(&t_instances::LIST, instances::list)
        .mount(&t_instances::RESTART, instances::restart)
        .mount(&t_caches::CLEAR, caches::clear)
        .mount(&t_logs::LOGS, logs::logs)
        .mount(&t_logs::EVENTS, logs::events)
        .mount(&t_logs::HUB_EVENTS, logs::hub_events)
        .mount(&t_access::GET, access::get)
        .mount(&t_access::PUT, access::put)
        .mount(&t_addresses::LIST, addresses::list)
        .mount(&t_addresses::ADD, addresses::add)
        .mount(&t_addresses::REMOVE, addresses::remove)
        .mount(&t_addresses::SET_PRIMARY, addresses::set_primary)
        .mount(&t_sources::GET, sources::get)
        .mount(&t_sources::PUT, sources::put)
        .mount(&t_sources::DELETE, sources::delete)
        .mount(&t_sources::UNFOLLOW, sources::unfollow)
        .mount(&t_secrets::LIST, secrets::list)
        .mount(&t_secrets::PUT, secrets::put)
        .mount(&t_secrets::DELETE, secrets::delete)
        .mount(&t_secrets::BATCH, secrets::batch)
        .mount(&t_foreign::UPLOAD, foreign_bundles::upload)
        .mount(&t_interpreters::LIST, interpreters::list)
        .mount(&t_types::LIST, content_types::list)
        .route(
            t_types::DETECT.path,
            checked(
                on(filter(t_types::DETECT.method), content_types::detect)
                    .layer(DefaultBodyLimit::max(detect_limit)),
            ),
        )
        .mount(&t_users::LIST, users::list)
        .mount(&t_users::CREATE, users::create)
        .mount(&t_users::GET, users::get)
        .mount(&t_users::UPDATE, users::update)
        .mount(&t_users::DELETE, users::delete)
        .mount(&t_identities::LIST, identities::list)
        .mount(&t_identities::CREATE, identities::create)
        .mount(&t_identities::DELETE, identities::delete)
        .mount(&t_groups::LIST, groups::list)
        .mount(&t_groups::CREATE, groups::create)
        .mount(&t_groups::GET, groups::get)
        .mount(&t_groups::PUT, groups::put)
        .mount(&t_groups::DELETE, groups::delete)
        .mount(&t_galaxies::LIST, galaxies::list)
        .mount(&t_galaxies::CREATE, galaxies::create)
        .mount(&t_galaxies::GET, galaxies::get)
        .mount(&t_galaxies::UPDATE, galaxies::update)
        .mount(&t_galaxies::DELETE, galaxies::delete)
        .mount(&t_galaxies::MEMBERS, galaxies::members)
        .mount(&t_galaxies::PUT_MEMBER, galaxies::put_member)
        .mount(&t_galaxies::DELETE_MEMBER, galaxies::delete_member)
        .mount(&t_galaxies::EVENTS, galaxies::events)
        .mount(&t_galaxies::PUT_BOUNDS, galaxy_spaces::put_bounds)
        .mount(&t_galaxies::SPACES, galaxy_spaces::list)
        .mount(&t_galaxies::CREATE_SPACE, galaxy_spaces::create)
        .mount(&t_galaxies::ADOPT, galaxy_spaces::adopt)
        .mount(&t_galaxies::PUT_OFFER, galaxy_spaces::put_offer)
        .mount(&t_galaxies::DELETE_OFFER, galaxy_spaces::delete_offer)
        .mount(&t_galaxies::SPACE_OFFERS, galaxy_spaces::offers_made)
        .mount(&t_galaxies::OFFERS, galaxy_spaces::offers)
        .mount(&t_galaxies::ACCEPT, galaxy_spaces::accept)
        .mount(&t_galaxies::DECLINE, galaxy_spaces::decline)
        .mount(&t_galaxies::VOLUMES, volumes::list)
        .mount(&t_galaxies::VOLUME, volumes::get)
        .mount(&t_galaxies::CREATE_VOLUME, volumes::create)
        .mount(&t_galaxies::UPDATE_VOLUME, volumes::update)
        .mount(&t_galaxies::DELETE_VOLUME, volumes::delete)
        .mount(&t_galaxies::RESTORE_VOLUME, volumes::restore)
        .mount(&t_galaxies::PUT_MOUNT, volumes::put_mount)
        .mount(&t_galaxies::DELETE_MOUNT, volumes::delete_mount)
        .mount(&t_roles::PERMISSIONS, roles::permissions)
        .mount(&t_roles::LIST, roles::list)
        .mount(&t_roles::GET, roles::get)
        .mount(&t_roles::CREATE, roles::create)
        .mount(&t_roles::UPDATE, roles::update)
        .mount(&t_roles::DELETE, roles::delete)
        .mount(&t_tokens::LIST, tokens::list)
        .mount(&t_tokens::GET, tokens::get)
        .mount(&t_tokens::CREATE, tokens::create)
        .mount(&t_tokens::DELETE, tokens::delete)
        .mount(&t_integrations::LIST, integrations::list)
        .mount(&t_integrations::CREATE, integrations::create)
        .mount(&t_integrations::DISCOVER, integrations::discover)
        .mount(&t_integrations::GET, integrations::get)
        .mount(&t_integrations::UPDATE, integrations::update)
        .mount(&t_integrations::DELETE, integrations::delete)
        .mount(
            &t_integrations::MY_CONNECTIONS,
            integrations::my_connections,
        )
        .mount(
            &t_integrations::DISCONNECT_MINE,
            integrations::disconnect_mine,
        )
        .mount(
            &t_integrations::DISCONNECT_USER,
            integrations::disconnect_user,
        )
        .mount(&t_hub::LIST_ATTACHMENTS, attachments::list)
        .mount(&t_hub::ATTACH, attachments::attach)
        .mount(&t_hub::DETACH, attachments::detach)
        .mount(&t_hub::APPROVE, attachments::approve)
        .mount(&t_hub::MY_GRANTS, attachments::my_grants)
        .mount(&t_hub::WITHDRAW_GRANT, attachments::withdraw_grant)
        .mount(&t_admin::STATUS, admin::status)
        .mount(&t_admin::BINARIES, admin::binaries)
        .mount(&types::backends::LIST, backends::list)
        .mount(&types::backends::SET_STATE, backends::set_state)
        .mount(&types::rebuilds::CREATE, rebuilds::create)
        .mount(&types::rebuilds::GET, rebuilds::get)
        .mount(&types::rebuilds::CANCEL, rebuilds::cancel)
        .mount(&types::nodes::LIST, nodes::list)
        .mount(&types::nodes::CONFIRMATION, nodes::confirmation)
        .mount(&types::nodes::CONFIRM, nodes::confirm)
        .mount(&types::nodes::DRAIN, nodes::drain)
        .mount(&types::images::LIST, images::list)
        .mount(&t_mail::GET, mail::get)
        .mount(&t_mail::PUT, mail::put)
        .mount(&t_mail::ME, mail::me)
        .mount(&t_mail::TEST, mail::test)
        .mount(&t_hooks::NOTIFY_GET, notify::get)
        .mount(&t_hooks::NOTIFY_PUT, notify::put)
        .mount(&t_hooks::NOTIFY_ROTATE, notify::rotate)
        .mount(&t_hooks::NOTIFY_TEST, notify::test)
        .mount(&t_hooks::NOTIFY_DELETE, notify::delete)
        .mount(&t_types::RELOAD, operator_types::reload)
        .route(
            t_types::CHECK.path,
            checked(
                on(filter(t_types::CHECK.method), operator_types::check).layer(
                    DefaultBodyLimit::max(detect_limit + t_types::MAX_DEFINITION_BYTES * 2),
                ),
            ),
        )
        .layer(DefaultBodyLimit::max(MAX_JSON_BYTES));
    let hub = api
        .merge(crate::web::routes())
        .fallback(unrouted)
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&app),
            crate::ext::gate,
        ))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&app),
            crate::dashboard::cors,
        ))
        .with_state(Arc::clone(&app));
    crate::ext::mount(&app, hub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_auth::access as rules;

    /// A principal as the router authenticates one.
    fn principal(
        role: openseat_store::model::ServerRole,
        scopes: Option<Vec<openseat_types::api::tokens::TokenScope>>,
        signed_in_at: Option<i64>,
    ) -> Principal {
        let mut user = openseat_store::conformance::user("someone");
        user.role = role;
        Principal {
            user,
            role,
            groups: Vec::new(),
            galaxies: std::sync::Arc::default(),
            scopes: scopes.map(|words| words.into_iter().map(Into::into).collect()),
            session: None,
            token: None,
            signed_in_at: None,
            login_token: false,
            session_signed_in_at: None,
            session_started_at: None,
            dashboard: signed_in_at.map(|_| openseat_auth::DashboardSession {
                session: openseat_types::id::SessionId::new(),
                signed_in_at,
                replaced_at: None,
            }),
            source_addr: None,
            roles: openseat_auth::permissions::RoleSnapshot::seeded(),
        }
    }

    /// C3: what a made token builds is for nobody's later builds.
    #[test]
    fn a_token_made_for_a_program_names_no_person() {
        use openseat_store::model::ServerRole::Publisher;
        let made = principal(Publisher, Some(Vec::new()), None);
        assert_eq!(person_of(&made), None);
        let mut login = made.clone();
        login.login_token = true;
        assert_eq!(person_of(&login), Some(login.user.id));
        let mut session = made.clone();
        session.session = Some(openseat_types::id::SessionId::new());
        assert_eq!(person_of(&session), Some(session.user.id));
        let dashboard = principal(Publisher, None, Some(1));
        assert_eq!(person_of(&dashboard), Some(dashboard.user.id));
    }

    /// The node of a pod (`GET /spaces/{name}/instances`) is shown to what
    /// the route table says is an administrator with the `admin` scope:
    /// an owner (no), an administrator's token without the scope (no), with
    /// it (yes), a dashboard token of an administrator with a fresh sign-in
    /// (yes), one with a stale sign-in or none (no, and nothing is refused),
    /// and a dashboard token of an owner (no).
    #[test]
    fn the_node_of_a_pod_is_for_an_administrator_with_the_scope_or_a_fresh_dashboard_sign_in() {
        use openseat_store::model::ServerRole::{Admin, Publisher};
        use openseat_types::api::tokens::TokenScope::{Admin as AdminScope, Read};
        let shows = |p: &Principal| {
            rules::holds_admin(&p.subject())
                && p.grant()
                    .covers(None)
                    .contains(openseat_types::permissions::Perm::ServerStatusRead)
        };
        let now = 10_000_000_000;
        assert!(!shows(&principal(Publisher, Some(vec![Read]), None)));
        assert!(!shows(&principal(Admin, Some(vec![Read]), None)));
        assert!(shows(&principal(Admin, Some(vec![Read, AdminScope]), None)));
        assert!(shows(&principal(Admin, None, None)));
        let row = route_table::row_for(&types::instances::LIST);
        let through = |role, signed_in_at| {
            let mut p = principal(role, None, signed_in_at);
            p.scopes = Some(
                route_table::check::dashboard_scopes(&p, row, now)
                    .expect("a read is never refused for freshness"),
            );
            shows(&p)
        };
        assert!(through(Admin, Some(now - 60_000)));
        assert!(!through(Admin, Some(now - 16 * 60_000)));
        assert!(!through(Admin, None));
        assert!(!through(Publisher, Some(now - 60_000)));
        // The row of an administrator's read still refuses the stale one.
        let stale = principal(Admin, None, Some(now - 16 * 60_000));
        let users = route_table::row_for(&types::users::LIST);
        assert!(route_table::check::dashboard_scopes(&stale, users, now).is_err());
    }

    #[test]
    fn a_list_is_cut_into_pages_that_join_without_gaps() {
        let items: Vec<u32> = (1..=5).collect();
        let key = |n: &u32| n.to_string();
        let first = page(items.clone(), key, None, Some(2)).unwrap();
        assert_eq!(first.items, [1, 2]);
        assert_eq!(first.next.as_deref(), Some("2"));
        let second = page(items.clone(), key, first.next.as_deref(), Some(2)).unwrap();
        assert_eq!(second.items, [3, 4]);
        let last = page(items.clone(), key, second.next.as_deref(), Some(2)).unwrap();
        assert_eq!(last.items, [5]);
        assert_eq!(last.next, None);
        // A page that ends exactly at the end of the list is the last one.
        let all = page(items.clone(), key, None, Some(5)).unwrap();
        assert_eq!(all.next, None);
        // A value that is not of this list is refused, not ignored.
        let err = page(items, key, Some("nine"), None).unwrap_err();
        assert_eq!(err.0.code, ErrorCode::RequestInvalid);
    }

    #[test]
    fn a_bearer_token_is_read_whatever_the_case_of_the_scheme() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer(&headers), None);
        headers.insert(header::AUTHORIZATION, "bearer ost_abc".parse().unwrap());
        assert_eq!(bearer(&headers), Some("ost_abc"));
        headers.insert(header::AUTHORIZATION, "Basic dXNlcg==".parse().unwrap());
        assert_eq!(bearer(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer  ".parse().unwrap());
        assert_eq!(bearer(&headers), None);
    }

    #[test]
    fn an_empty_body_reads_as_an_empty_object() {
        let read: types::versions::ActivateVersion = parse_json(b"").unwrap();
        assert!(!read.keep_settings);
        // A deployment names its bundle or its source; the handler refuses
        // one that names neither.
        let read: types::deployments::CreateDeployment = parse_json(b"").unwrap();
        assert!(read.bundle_id.is_none() && read.from_source.is_none());
        let err =
            parse_json::<types::deployments::CreateDeployment>(b"{\"bundle_id\":1}").unwrap_err();
        assert_eq!(err.0.code, ErrorCode::RequestInvalid);
        let err = parse_json::<types::versions::ActivateVersion>(b"{\"x\":1}").unwrap_err();
        assert!(err.0.message.contains("unknown field"), "{}", err.0.message);
    }
}
