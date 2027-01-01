//! A small server that speaks the API's types, and a way to run the built
//! `openseat` against it with a home directory of its own.

#![allow(dead_code)]

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use openseat_types::api::meta::{ContentMode, Meta};
use openseat_types::api::{ErrorBody, SseFrame};
use openseat_types::error::{Error, ErrorCode};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// The token the mock accepts.
pub const TOKEN: &str = "ost_test_token_0123456789abcdef";

/// One request as the mock received it.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    /// Header names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn is(&self, method: &str, path: &str) -> bool {
        self.method == method && self.path == path
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// The body as the request type, which refuses fields it does not know.
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        assert_eq!(
            self.header("content-type"),
            Some("application/json"),
            "{} {}",
            self.method,
            self.path
        );
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "{} {} sent a body that is not its request type: {e}",
                self.method, self.path
            )
        })
    }
}

/// What the mock answers.
pub enum Reply {
    Json(u16, serde_json::Value),
    Empty(u16),
    /// An event stream that ends after these frames.
    Sse(Vec<SseFrame>),
    /// An event stream given as its bytes.
    SseRaw(String),
    /// A body that is not JSON.
    Text(u16, String),
    Redirect(String),
    /// No answer for a long time.
    Hang,
    /// The connection is closed without an answer.
    Cut,
}

pub fn json(status: u16, value: &impl Serialize) -> Option<Reply> {
    Some(Reply::Json(status, serde_json::to_value(value).unwrap()))
}

pub fn error(code: ErrorCode, message: &str) -> Option<Reply> {
    let body = ErrorBody::from(Error::new(code, message)).request_id("req-0193");
    json(body.http_status(), &body)
}

type Handler = dyn Fn(&Recorded) -> Option<Reply> + Send + Sync;

struct Shared {
    handler: Box<Handler>,
    requests: Mutex<Vec<Recorded>>,
    meta: Meta,
}

pub struct Mock {
    pub url: String,
    shared: Arc<Shared>,
    _runtime: tokio::runtime::Runtime,
}

pub fn meta() -> Meta {
    Meta {
        server_version: "0.1.0".into(),
        api_versions: vec!["v1".into()],
        project_schema_versions: vec![1],
        content_mode: ContentMode::Subdomain,
        content_domain: Some("apps.example.com".into()),
        content_host: None,
        features: vec![],
        limits: None,
        providers: vec![],
        galaxies: true,
    }
}

async fn handle(
    State(shared): State<Arc<Shared>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let recorded = Recorded {
        method: method.as_str().to_owned(),
        path: uri.path().to_owned(),
        query: uri.query().unwrap_or("").to_owned(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
            .collect(),
        body: body.to_vec(),
    };
    shared.requests.lock().unwrap().push(recorded.clone());

    let open = [
        "/api/v1/meta",
        "/api/v1/auth/token",
        "/api/v1/auth/password",
    ];
    let reply = if let Some(reply) = (shared.handler)(&recorded) {
        reply
    } else if recorded.is("GET", "/api/v1/meta") {
        Reply::Json(200, serde_json::to_value(&shared.meta).unwrap())
    } else if !open.contains(&recorded.path.as_str())
        && recorded.header("authorization") != Some(&format!("Bearer {TOKEN}"))
    {
        let body = ErrorBody::from(Error::new(
            ErrorCode::AuthInvalidCredentials,
            "The token is not valid.",
        ));
        Reply::Json(401, serde_json::to_value(body).unwrap())
    } else {
        let body = ErrorBody::from(Error::new(
            ErrorCode::RequestNotFound,
            "There is no such thing.",
        ));
        Reply::Json(404, serde_json::to_value(body).unwrap())
    };
    let response = Response::builder();
    match reply {
        Reply::Json(status, value) => response
            .status(status)
            .header("content-type", "application/json")
            .body(Body::from(value.to_string())),
        Reply::Empty(status) => response.status(status).body(Body::empty()),
        Reply::Sse(frames) => {
            response
                .header("content-type", "text/event-stream")
                .body(Body::from(
                    frames.iter().map(SseFrame::encode).collect::<String>(),
                ))
        }
        Reply::SseRaw(text) => response
            .header("content-type", "text/event-stream")
            .body(Body::from(text)),
        Reply::Text(status, text) => response.status(status).body(Body::from(text)),
        Reply::Redirect(to) => response
            .status(StatusCode::FOUND)
            .header("location", to)
            .body(Body::empty()),
        Reply::Hang => {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            response.status(504).body(Body::empty())
        }
        // The task of the connection ends here, and the connection with it.
        Reply::Cut => std::panic::resume_unwind(Box::new("cut")),
    }
    .unwrap()
}

impl Mock {
    /// Starts a server. `handler` answers a request, or returns `None` for
    /// the default: `/meta`, then `401` without the token, then `404`.
    pub fn start(handler: impl Fn(&Recorded) -> Option<Reply> + Send + Sync + 'static) -> Mock {
        Self::start_with_meta(meta(), handler)
    }

    pub fn start_with_meta(
        meta: Meta,
        handler: impl Fn(&Recorded) -> Option<Reply> + Send + Sync + 'static,
    ) -> Mock {
        let shared = Arc::new(Shared {
            handler: Box::new(handler),
            requests: Mutex::new(Vec::new()),
            meta,
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .fallback(handle)
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(shared.clone());
        runtime.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Mock {
            url,
            shared,
            _runtime: runtime,
        }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.shared.requests.lock().unwrap().clone()
    }

    /// The requests with this method and path, in order.
    pub fn calls(&self, method: &str, path: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.is(method, path))
            .collect()
    }
}

/// How a run of the CLI ended.
#[derive(Debug)]
pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Ran {
    /// Everything it printed.
    pub fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }

    #[track_caller]
    pub fn expect(self, code: i32) -> Ran {
        assert_eq!(self.code, code, "{self:#?}");
        self
    }

    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("standard output is not the API type: {e}\n{self:#?}"))
    }
}

/// A home directory of its own for one test.
pub struct Home {
    pub dir: tempfile::TempDir,
}

impl Home {
    pub fn new() -> Home {
        Home {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn config_path(&self) -> PathBuf {
        self.path().join("config/openseat/config.toml")
    }

    /// A project directory inside the home.
    pub fn project(&self, name: &str) -> PathBuf {
        let path = self.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// The command, with nothing of this machine's environment but `PATH`.
    pub fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_openseat"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path())
            .env("XDG_CONFIG_HOME", self.path().join("config"))
            .current_dir(self.path());
        command
    }

    /// The command with the mock's address and token in the environment,
    /// as in CI.
    pub fn signed_in(&self, mock: &Mock) -> Command {
        let mut command = self.command();
        command
            .env("OPENSEAT_SERVER", &mock.url)
            .env("OPENSEAT_TOKEN", TOKEN);
        command
    }
}

/// Runs a command to its end, with `input` on its standard input.
pub fn run(command: &mut Command, input: &str) -> Ran {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that ends without reading its input, as one refused for
    // its arguments, may close the pipe before the input is written.
    if let Err(e) = child.stdin.take().unwrap().write_all(input.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
    }
    let output = child.wait_with_output().unwrap();
    Ran {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The names of the entries of a `tar.gz` archive, in its order.
pub fn archive_names(bytes: &[u8]) -> Vec<String> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    archive
        .entries()
        .unwrap()
        .map(|e| {
            let entry = e.unwrap();
            let header = entry.header();
            assert_eq!(header.mtime().unwrap(), 0, "an entry carries a time");
            assert_eq!(header.uid().unwrap(), 0, "an entry carries an owner");
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            assert!(!path.starts_with('/') && !path.contains(".."), "{path}");
            path
        })
        .collect()
}
