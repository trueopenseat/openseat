//! The one way the CLI calls the server: the address and token of a
//! [`Target`], the `/meta` check, and errors decoded into the API's type.

use crate::config::Target;
use crate::output::{Failure, Result, UnknownError, clean};
use openseat_types::api::device::{DeviceTokenError, DeviceTokenRequest, DeviceTokenResponse};
use openseat_types::api::meta::Meta;
use openseat_types::api::{
    self, API_VERSION, AUTHORIZATION, ErrorBody, IF_MATCH, Method, Page, SseDecoder, SseFrame,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::VecDeque;
use std::io::Read;
use std::time::Duration;
use ureq::http;

/// The largest answer that is read into memory. A stream is not limited.
const MAX_BODY: u64 = 32 * 1024 * 1024;

/// Which token a request presents.
#[derive(Clone, Copy)]
pub enum Auth<'a> {
    /// None: `/meta` and the password exchange.
    None,
    /// The stored token. The request is not sent without one.
    Token,
    /// A change token, accepted once.
    Bearer(&'a str),
}

/// A body to send.
pub enum Payload<'a> {
    Empty,
    Json(Vec<u8>),
    Bundle(&'a [u8]),
}

impl Payload<'_> {
    pub fn json(value: &impl Serialize) -> Result<Payload<'static>> {
        serde_json::to_vec(value)
            .map(Payload::Json)
            .map_err(|e| Failure::usage(format!("the request could not be written: {e}")))
    }
}

/// An answer with a status below 300.
pub struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_str(&self.body).map_err(|e| {
            Failure::unreachable(format!(
                "the server's answer could not be read ({}); the server and this CLI may be of different releases",
                // It quotes what the server sent.
                clean(&e.to_string())
            ))
        })
    }
}

/// How long a request may wait for its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// An ordinary call: a minute.
    Short,
    /// Uploads and event streams, which have no limit on their length,
    /// only on how long the connection may be silent.
    Long,
    /// A deployment from a Git source, answered once the Hub fetched the
    /// repository: longer than the most `limits.source_download_time`
    /// allows, with the unpacking and storing after it.
    Fetch,
    /// A deployment that queues behind another of its space: the Hub
    /// answers once that one has ended, or once it has waited for as long as
    /// one may take.
    Queue,
}

/// How long the CLI waits for the answer to a deployment from a source.
pub const FETCH_WAIT: Duration = Duration::from_secs(45 * 60);

/// How long the CLI waits for the answer to a deployment that queues. The
/// Hub's own limit follows its configuration, which the CLI does not know,
/// and is 40 minutes by default; this is for a connection that died unseen,
/// since the HTTP library has no keep-alive of TCP.
pub const QUEUE_WAIT: Duration = Duration::from_secs(2 * 60 * 60);

/// What a deployment that queued adds when its answer did not come in time.
const QUEUE_HINT: &str = "The deployment it waited for goes on. This one may have begun or not: \
     `openseat events` lists the space's deployments, and `openseat deploy --follow <ID>` follows \
     one. If it did not begin, deploy again.";

/// How long the answer to a deployment's request may take.
fn wait_for_deployment(request: &api::deployments::CreateDeployment) -> Wait {
    if request.wait {
        Wait::Queue
    } else if request.from_source.is_some() {
        Wait::Fetch
    } else {
        Wait::Short
    }
}

pub struct Client {
    agent: ureq::Agent,
    long_agent: ureq::Agent,
    fetch_agent: ureq::Agent,
    queue_agent: ureq::Agent,
    pub server: String,
    token: Option<String>,
    pub meta: Meta,
}

fn agent(wait: Wait) -> ureq::Agent {
    // The provider is named here: ureq is built without one of its own,
    // so that it brings no list of root certificates with it.
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .build();
    let builder = ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(format!("openseat-cli/{}", openseat_types::VERSION))
        // An error status is read for its body, not turned into an error.
        .http_status_as_error(false)
        // A redirect is never followed: the token must not travel to an
        // address the user did not name.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_resolve(Some(Duration::from_secs(10)))
        .timeout_connect(Some(Duration::from_secs(10)));
    let builder = match wait {
        Wait::Long => builder
            .timeout_per_read(Some(Duration::from_secs(120)))
            .timeout_per_write(Some(Duration::from_secs(120)))
            .timeout_recv_response(Some(Duration::from_secs(600)))
            .accept_encoding("identity"),
        Wait::Fetch | Wait::Queue => builder
            .timeout_send_request(Some(Duration::from_secs(30)))
            .timeout_send_body(Some(Duration::from_secs(60)))
            .timeout_recv_response(Some(if wait == Wait::Queue {
                QUEUE_WAIT
            } else {
                FETCH_WAIT
            }))
            .timeout_recv_body(Some(Duration::from_secs(60))),
        Wait::Short => builder
            .timeout_send_request(Some(Duration::from_secs(30)))
            .timeout_send_body(Some(Duration::from_secs(60)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_recv_body(Some(Duration::from_secs(60))),
    };
    builder.build().into()
}

/// What a failed upload adds when its connection was reset or closed.
pub const UPLOAD_CUT_HINT: &str = "The Hub may have refused the upload as too slow or too long. \
     Its operator sets these limits as limits.upload_time and limits.upload_min_per_minute in \
     [limits] of the Hub's configuration; see request.timeout in docs/troubleshooting.md.";

/// Whether an error is a connection that was reset or closed under the
/// request.
fn is_cut(e: &ureq::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        e,
        ureq::Error::Io(io) if matches!(
            io.kind(),
            ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
        )
    )
}

fn is_loopback(server: &str) -> bool {
    let host = server.split("://").nth(1).unwrap_or(server);
    host.starts_with("localhost")
        || host.starts_with("127.")
        || host.starts_with("[::1]")
        || host == "::1"
}

impl Client {
    /// Asks the server what it is and refuses to continue when it does not
    /// serve the API version this CLI speaks.
    pub fn connect(target: &Target) -> Result<Client> {
        let mut client = Client {
            agent: agent(Wait::Short),
            long_agent: agent(Wait::Long),
            fetch_agent: agent(Wait::Fetch),
            queue_agent: agent(Wait::Queue),
            server: target.server.clone(),
            token: target.token.clone(),
            meta: Meta {
                server_version: String::new(),
                api_versions: Vec::new(),
                project_schema_versions: Vec::new(),
                content_mode: api::meta::ContentMode::Subdomain,
                content_domain: None,
                content_host: None,
                features: Vec::new(),
                limits: None,
                providers: Vec::new(),
                galaxies: true,
            },
        };
        let reply = client.send(
            Method::Get,
            api::meta::GET.path,
            Payload::Empty,
            None,
            Auth::None,
        )?;
        client.meta = serde_json::from_str(&reply.body).map_err(|_| {
            Failure::unreachable(format!(
                "{} answered, but not as an Open Seat Hub does; check the server address",
                client.server
            ))
        })?;
        client.check_version()?;
        if client.token.is_some()
            && client.server.starts_with("http://")
            && !is_loopback(&client.server)
        {
            eprintln!(
                "warning: {} is not an https address; the token is sent unencrypted",
                client.server
            );
        }
        Ok(client)
    }

    /// Refuses, in the words of the Hub, what is about galaxies on a Hub that
    /// has them turned off. The Hub refuses it too, but a command may look for
    /// a space or a galaxy first, and would then say what to do about that.
    pub fn require_galaxies(&self) -> Result<()> {
        if self.meta.galaxies {
            return Ok(());
        }
        Err(openseat_types::galaxies::turned_off().into())
    }

    /// Whether the client holds a token to send.
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// A client that has not asked the server anything, for tests.
    #[cfg(test)]
    pub(crate) fn offline(server: &str, server_version: &str) -> Client {
        Client {
            agent: agent(Wait::Short),
            long_agent: agent(Wait::Long),
            fetch_agent: agent(Wait::Fetch),
            queue_agent: agent(Wait::Queue),
            server: server.to_owned(),
            token: None,
            meta: Meta {
                server_version: server_version.to_owned(),
                api_versions: Vec::new(),
                project_schema_versions: Vec::new(),
                content_mode: api::meta::ContentMode::Subdomain,
                content_domain: None,
                content_host: None,
                features: Vec::new(),
                limits: None,
                providers: Vec::new(),
                galaxies: true,
            },
        }
    }

    fn check_version(&self) -> Result<()> {
        let served = &self.meta.api_versions;
        if served.iter().any(|v| v == API_VERSION) {
            return Ok(());
        }
        let number = |v: &str| v.strip_prefix('v').and_then(|n| n.parse::<u32>().ok());
        let mine = number(API_VERSION).unwrap_or(1);
        let advice = if served.iter().filter_map(|v| number(v)).all(|n| n > mine) {
            "This CLI is too old for the server: install the CLI release that matches the server."
        } else {
            "The server is too old for this CLI: install the CLI release that matches the server, or upgrade the server."
        };
        Err(Failure::unreachable(format!(
            "the server at {} (version {}) serves API {}, and this CLI (version {}) speaks {API_VERSION}. {advice}",
            self.server,
            crate::output::clean(&self.meta.server_version),
            if served.is_empty() {
                "no version".to_owned()
            } else {
                crate::output::clean(&served.join(", "))
            },
            openseat_types::VERSION,
        )))
    }

    pub fn signed_in(&self) -> bool {
        self.token.is_some()
    }

    fn not_signed_in(&self) -> Failure {
        Failure::NotSignedIn(format!(
            "not signed in to {}. Run `openseat login`, or set OPENSEAT_TOKEN.",
            self.server
        ))
    }

    fn transport(&self, e: &ureq::Error) -> Failure {
        let why = match e {
            ureq::Error::Timeout(_) => "it did not answer in time".to_owned(),
            ureq::Error::HostNotFound => "its name was not found".to_owned(),
            ureq::Error::ConnectionFailed => "the connection was refused".to_owned(),
            other => other.to_string(),
        };
        Failure::unreachable(format!("cannot reach the server at {}: {why}", self.server))
    }

    /// The failure of a deployment that queued and got no answer in time.
    fn queue_late(&self, e: &ureq::Error) -> Failure {
        match self.transport(e) {
            Failure::Unreachable(message) => {
                Failure::unreachable(format!("{message}. {QUEUE_HINT}"))
            }
            other => other,
        }
    }

    /// The failure of an upload whose connection was reset or closed while
    /// it was sent. The Hub ends an upload that is too slow or too long
    /// with `408`; a client still sending may then see only the closed
    /// connection, so the failure says what may have happened.
    fn upload_cut(&self, e: &ureq::Error) -> Failure {
        let Failure::Unreachable(message) = self.transport(e) else {
            return self.transport(e);
        };
        Failure::unreachable(format!("{message}. {UPLOAD_CUT_HINT}"))
    }

    fn open(
        &self,
        long: Wait,
        method: Method,
        path: &str,
        payload: Payload<'_>,
        headers: &[(&str, String)],
        auth: Auth<'_>,
    ) -> Result<http::Response<ureq::Body>> {
        let response = self.open_any(long, method, path, payload, headers, auth)?;
        let status = response.status().as_u16();
        if status < 300 {
            return Ok(response);
        }
        Err(self.error(status, response))
    }

    /// One poll of the sign-in through the browser. The answers of the
    /// grant (`authorization_pending` and the others) come with status
    /// `400` and a shape of their own; they are `Ok(Err(..))` here.
    pub fn device_token(
        &self,
        request: &DeviceTokenRequest,
    ) -> Result<std::result::Result<DeviceTokenResponse, DeviceTokenError>> {
        let headers = [("Accept", "application/json".to_owned())];
        let mut response = self.open_any(
            Wait::Short,
            Method::Post,
            api::device::TOKEN.path,
            Payload::json(request)?,
            &headers,
            Auth::None,
        )?;
        let status = response.status().as_u16();
        if status != 200 && status != 400 {
            return Err(self.error(status, response));
        }
        let text = response
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_to_string()
            .unwrap_or_default();
        if status == 200 {
            return serde_json::from_str(&text).map(Ok).map_err(|_| {
                Failure::unreachable(format!(
                    "the server at {} answered the sign-in with something this CLI cannot read",
                    self.server
                ))
            });
        }
        if let Ok(answer) = serde_json::from_str::<DeviceTokenError>(&text) {
            return Ok(Err(answer));
        }
        if let Ok(body) = serde_json::from_str::<ErrorBody>(&text) {
            return Err(body.into());
        }
        Err(Failure::unreachable(format!(
            "the server at {} answered 400 without an error this CLI can read",
            self.server
        )))
    }

    /// Sends a request and returns the answer, whatever its status.
    fn open_any(
        &self,
        long: Wait,
        method: Method,
        path: &str,
        payload: Payload<'_>,
        headers: &[(&str, String)],
        auth: Auth<'_>,
    ) -> Result<http::Response<ureq::Body>> {
        let mut request = http::Request::builder()
            .method(method.as_str())
            .uri(format!("{}{path}", self.server));
        match auth {
            Auth::None => {}
            Auth::Token => {
                let token = self.token.as_deref().ok_or_else(|| self.not_signed_in())?;
                request = request.header(AUTHORIZATION, format!("Bearer {token}"));
            }
            Auth::Bearer(token) => {
                request = request.header(AUTHORIZATION, format!("Bearer {token}"));
            }
        }
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let agent = match long {
            Wait::Short => &self.agent,
            Wait::Long => &self.long_agent,
            Wait::Fetch => &self.fetch_agent,
            Wait::Queue => &self.queue_agent,
        };
        let bad = |e: http::Error| Failure::usage(format!("the request could not be built: {e}"));
        let uploading = matches!(payload, Payload::Bundle(_));
        let response = match payload {
            Payload::Empty => agent.run(request.body(()).map_err(bad)?),
            Payload::Json(bytes) => agent.run(
                request
                    .header("Content-Type", "application/json")
                    .body(&bytes[..])
                    .map_err(bad)?,
            ),
            Payload::Bundle(bytes) => agent.run(
                request
                    .header("Content-Type", api::BUNDLE_CONTENT_TYPE)
                    .body(bytes)
                    .map_err(bad)?,
            ),
        }
        .map_err(|e| {
            if uploading && is_cut(&e) {
                self.upload_cut(&e)
            } else if long == Wait::Queue && matches!(e, ureq::Error::Timeout(_)) {
                self.queue_late(&e)
            } else {
                self.transport(&e)
            }
        })?;
        Ok(response)
    }

    /// Turns an answer that is not a success into a failure.
    fn error(&self, status: u16, mut response: http::Response<ureq::Body>) -> Failure {
        if (300..400).contains(&status) {
            let to = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("another address");
            return Failure::unreachable(format!(
                "the server at {} redirects to {}. The CLI does not follow redirects, so that a token is never sent to another host; use the address the server redirects to.",
                self.server,
                crate::output::clean(to)
            ));
        }
        let header_id = response
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let text = response
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_to_string()
            .unwrap_or_default();
        if let Ok(mut body) = serde_json::from_str::<ErrorBody>(&text) {
            if body.request_id.is_none() {
                body.request_id = header_id;
            }
            return body.into();
        }
        // An error with a code of a later release still has a code and a
        // message to show.
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text)
            && value["code"].is_string()
            && value["message"].is_string()
        {
            if value["request_id"].is_null() {
                value["request_id"] = header_id.into();
            }
            return Failure::Unknown(Box::new(UnknownError::of(value)));
        }
        if status == 401 {
            return self.not_signed_in();
        }
        Failure::unreachable(format!(
            "the server at {} answered {status} without an error this CLI can read; a proxy in front of it may have answered instead",
            self.server
        ))
    }

    /// Sends a request and reads the whole answer.
    pub fn send(
        &self,
        method: Method,
        path: &str,
        payload: Payload<'_>,
        if_match: Option<i64>,
        auth: Auth<'_>,
    ) -> Result<Reply> {
        let wait = if matches!(payload, Payload::Bundle(_)) {
            Wait::Long
        } else {
            Wait::Short
        };
        self.send_waiting(wait, method, path, payload, if_match, auth)
    }

    /// [`Client::send`], waiting for the answer as long as an upload is
    /// waited for: for a request the Hub may answer only after it waited
    /// for other work, such as the deletion of a space (C131(7)).
    pub fn send_long(
        &self,
        method: Method,
        path: &str,
        payload: Payload<'_>,
        if_match: Option<i64>,
        auth: Auth<'_>,
    ) -> Result<Reply> {
        self.send_waiting(Wait::Long, method, path, payload, if_match, auth)
    }

    fn send_waiting(
        &self,
        wait: Wait,
        method: Method,
        path: &str,
        payload: Payload<'_>,
        if_match: Option<i64>,
        auth: Auth<'_>,
    ) -> Result<Reply> {
        let headers: Vec<(&str, String)> = if_match
            .map(|revision| (IF_MATCH, api::if_match_value(revision)))
            .into_iter()
            .chain([("Accept", "application/json".to_owned())])
            .collect();
        self.send_headers(wait, method, path, payload, &headers, auth)
    }

    fn send_headers(
        &self,
        wait: Wait,
        method: Method,
        path: &str,
        payload: Payload<'_>,
        headers: &[(&str, String)],
        auth: Auth<'_>,
    ) -> Result<Reply> {
        let mut response = self.open(wait, method, path, payload, headers, auth)?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_string()
            .map_err(|e| self.transport(&e))?;
        Ok(Reply { status, body })
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.send(Method::Get, path, Payload::Empty, None, Auth::Token)?
            .parse()
    }

    /// Sends a JSON body with the stored token and reads a JSON answer.
    pub fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
        if_match: Option<i64>,
    ) -> Result<T> {
        self.send(method, path, Payload::json(body)?, if_match, Auth::Token)?
            .parse()
    }

    /// As [`Client::call`], with an `If-Match` value that is more than a
    /// revision: that of a variant's mail settings, such as `apac:1`.
    pub fn call_tagged<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
        tag: String,
    ) -> Result<T> {
        let headers = [(IF_MATCH, tag), ("Accept", "application/json".to_owned())];
        self.send_headers(
            Wait::Short,
            method,
            path,
            Payload::json(body)?,
            &headers,
            Auth::Token,
        )?
        .parse()
    }

    /// Asks for a deployment, and waits for the answer as long as it may
    /// take: [`FETCH_WAIT`] for one from a Git source, [`QUEUE_WAIT`] for
    /// one that queues behind another.
    pub fn create_deployment(
        &self,
        path: &str,
        body: &api::deployments::CreateDeployment,
    ) -> Result<crate::answers::Deployment> {
        self.send_waiting(
            wait_for_deployment(body),
            Method::Post,
            path,
            Payload::json(body)?,
            None,
            Auth::Token,
        )?
        .parse()
    }

    /// Sends a request without a body and reads a JSON answer.
    pub fn call_empty<T: DeserializeOwned>(&self, method: Method, path: &str) -> Result<T> {
        self.send(method, path, Payload::Empty, None, Auth::Token)?
            .parse()
    }

    /// `GET /admin/images` (stage 4.3): the images each backend found, one
    /// per configured image, with the older ids versions still need
    /// (`openseat admin images`, piece 4.3-I). A Hub of piece 4.3-D
    /// answers `501` with `request.not_built`.
    pub fn images(&self) -> Result<Vec<api::images::ImageInfo>> {
        self.get(api::images::LIST.path)
    }

    /// `GET /admin/nodes` (stage 5, piece 5.2a2): the members of the
    /// cluster.
    pub fn nodes(&self) -> Result<api::nodes::NodesResponse> {
        self.get(api::nodes::LIST.path)
    }

    /// `GET /admin/nodes/confirmation` (stage 5, C98).
    pub fn confirmation(&self) -> Result<api::nodes::Confirmation> {
        self.get(api::nodes::CONFIRMATION.path)
    }

    /// `POST /admin/nodes/confirmation`: records the confirmation.
    pub fn confirm_nodes(&self) -> Result<api::nodes::Confirmation> {
        self.call(
            Method::Post,
            api::nodes::CONFIRM.path,
            &serde_json::json!({}),
            None,
        )
    }

    /// `POST /admin/nodes/{name}/drain` (stage 5, piece 5.2e1).
    pub fn drain_node(
        &self,
        name: &str,
        deadline: Option<openseat_types::units::Duration>,
    ) -> Result<api::nodes::NodeStatus> {
        self.call(
            Method::Post,
            &api::nodes::drain_path(name),
            &api::nodes::DrainRequest { deadline },
            None,
        )
    }

    /// Reads every page of a list. `path` gets the `after` of the page
    /// before and returns the path with its query.
    pub fn list_all<T: DeserializeOwned>(
        &self,
        path: impl Fn(Option<String>) -> String,
    ) -> Result<Page<T>> {
        let mut items = Vec::new();
        self.each_page(path, |page: Page<T>| {
            items.extend(page.items);
            page.next
        })?;
        Ok(Page::last(items))
    }

    /// Gives every page of a list to `take`, which answers with the page's
    /// `next`.
    pub fn each_page<P: DeserializeOwned>(
        &self,
        path: impl Fn(Option<String>) -> String,
        mut take: impl FnMut(P) -> Option<String>,
    ) -> Result<()> {
        let mut after = None;
        // A server that never ends its list must not hold the CLI for ever.
        for _ in 0..10_000 {
            match take(self.get(&path(after.take()))?) {
                Some(next) => after = Some(next),
                None => return Ok(()),
            }
        }
        Err(Failure::unreachable(
            "the server's list did not end after 10000 pages",
        ))
    }

    /// Opens an event stream.
    pub fn stream(&self, path: &str, last_event_id: Option<&str>) -> Result<EventStream> {
        let mut headers = vec![("Accept", api::EVENT_STREAM.to_owned())];
        if let Some(id) = last_event_id {
            headers.push(("Last-Event-ID", id.to_owned()));
        }
        let response = self.open(
            Wait::Long,
            Method::Get,
            path,
            Payload::Empty,
            &headers,
            Auth::Token,
        )?;
        Ok(EventStream {
            reader: Box::new(response.into_body().into_reader()),
            decoder: SseDecoder::new(),
            ready: VecDeque::new(),
        })
    }
}

/// How an event stream stopped before its last event.
#[derive(Debug)]
pub struct Broken;

/// The frames of an event stream, as they arrive.
pub struct EventStream {
    reader: Box<dyn Read>,
    decoder: SseDecoder,
    ready: VecDeque<SseFrame>,
}

impl EventStream {
    /// The next frame; `Ok(None)` when the server closed the stream.
    pub fn next_frame(&mut self) -> std::result::Result<Option<SseFrame>, Broken> {
        let mut buffer = [0u8; 8192];
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Some(frame));
            }
            let n = self.reader.read(&mut buffer).map_err(|_| Broken)?;
            if n == 0 {
                return Ok(None);
            }
            let frames = self.decoder.push(&buffer[..n]).map_err(|_| Broken)?;
            self.ready.extend(frames);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deployment_from_a_source_is_waited_for_longer_than_the_hub_may_fetch() {
        let most = openseat_types::config::SOURCE_DOWNLOAD_TIME_RANGE.1;
        assert!(FETCH_WAIT > Duration::from_secs(most + 10 * 60));
    }

    #[test]
    fn a_deployment_that_queues_is_waited_for_longer_than_a_minute() {
        let mut request = api::deployments::CreateDeployment {
            bundle_id: None,
            from_source: None,
            wait: false,
            foreign_bundle_id: None,
            keep_settings: false,
            clean_build: false,
        };
        assert_eq!(wait_for_deployment(&request), Wait::Short);
        request.wait = true;
        assert_eq!(wait_for_deployment(&request), Wait::Queue);
        let limit = |wait| agent(wait).config().timeouts().recv_response;
        assert_eq!(limit(Wait::Queue), Some(QUEUE_WAIT));
        assert_eq!(limit(Wait::Fetch), Some(FETCH_WAIT));
        assert_eq!(QUEUE_WAIT, Duration::from_secs(2 * 60 * 60));
    }

    #[test]
    fn a_deployment_that_queued_without_an_answer_says_how_to_go_on() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut client = Client::offline(&format!("http://127.0.0.1:{port}"), "0");
        client.queue_agent = ureq::Agent::config_builder()
            .timeout_recv_response(Some(Duration::from_millis(200)))
            .build()
            .into();
        let asked = client.open(
            Wait::Queue,
            Method::Post,
            "/api/v1/spaces/s/deployments",
            Payload::Empty,
            &[],
            Auth::None,
        );
        let Err(Failure::Unreachable(message)) = asked else {
            panic!("nobody answers");
        };
        for part in ["did not answer in time", "goes on", "--follow <ID>"] {
            assert!(message.contains(part), "{part}: {message}");
        }
    }

    #[test]
    fn an_upload_cut_by_the_server_says_it_may_have_been_too_slow() {
        // A server that reads the start of the request, then closes the
        // connection while the body is still being sent: the system
        // answers what arrives after with a reset.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = [0u8; 1024];
            let _ = stream.read(&mut head);
        });
        let client = Client::offline(&format!("http://127.0.0.1:{port}"), "0");
        let bundle = vec![0u8; 64 << 20];
        let Err(failure) = client.send(
            Method::Post,
            "/api/v1/spaces/s/bundles",
            Payload::Bundle(&bundle),
            None,
            Auth::None,
        ) else {
            panic!("the upload was cut");
        };
        server.join().unwrap();
        let Failure::Unreachable(message) = failure else {
            panic!("{failure:?}");
        };
        assert!(message.contains(UPLOAD_CUT_HINT), "{message}");
        // Other requests are not told so.
        let refused = ureq::Error::ConnectionFailed;
        assert!(!is_cut(&refused));
    }

    #[test]
    fn the_image_list_is_read_from_its_route_with_the_token() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            let body = "[]";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8(head).unwrap()
        });
        let mut client = Client::offline(&format!("http://127.0.0.1:{port}"), "0");
        client.token = Some("ost_test".into());
        assert_eq!(client.images().unwrap(), Vec::new());
        let head = server.join().unwrap();
        assert!(
            head.starts_with("GET /api/v1/admin/images HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer ost_test"),
            "{head}"
        );
    }

    #[test]
    fn only_local_addresses_count_as_loopback() {
        assert!(is_loopback("http://127.0.0.1:8080"));
        assert!(is_loopback("http://localhost:3000"));
        assert!(is_loopback("http://[::1]:3000"));
        assert!(!is_loopback("http://hub.example.com"));
    }
}
