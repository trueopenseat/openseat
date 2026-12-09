#![cfg(feature = "connect")]
//! Publishing through the Connect extension: uploading a bundle, deploying
//! it, and following the task to its end, as Connect's clients do (stage
//! 3b, piece D of 3b.1); the refusals of §2; the identity header of §6;
//! and the real command-line clients, when they are installed.
//!
//! The Hub is the real one behind its real listener, built inside the test
//! process with the testing-only `process` backend. What each test needs:
//!
//! *   Most tests use a stand-in for uv, so that a deployment converts and
//!     then fails in its `restore` phase without the network.
//! *   `a_fastapi_application_is_published_and_reads_its_viewer` and
//!     `the_recorded_bundle_unpinned_is_reported` run the real uv against
//!     the package index, as the `e2e_*` tests do: uv on the `PATH`,
//!     Python at `/usr/local/bin/python3`, and a network that reaches
//!     `pypi.org` and `files.pythonhosted.org`.
//! *   `an_r_shiny_bundle_converts_and_plans` needs R with `Rscript` beside
//!     it. It restores from a repository that does not answer, so it ends
//!     in the `restore` phase, unless `OPENSEAT_TEST_R_REPOSITORY` names a
//!     Package Manager repository to restore from; then it must succeed.
//!     `OPENSEAT_SKIP_R_TESTS=1` skips it.
//! *   `rsconnect_python_deploys_to_the_hub` runs `rsconnect-python` when
//!     `OPENSEAT_RSCONNECT` names the program, and
//!     `r_rsconnect_deploys_to_the_hub` runs R's `rsconnect` when
//!     `OPENSEAT_RSCRIPT` names `Rscript` and its library holds `rsconnect`
//!     and `shiny`. Each says that it was skipped otherwise, and fails
//!     instead where `OPENSEAT_REQUIRE_CLIENTS=1`. CI installs both
//!     clients at pinned versions, sets both variables, and sets
//!     `OPENSEAT_REQUIRE_CLIENTS=1` in the step that runs these tests.

mod common;

use axum::body::Body;
use axum::http::{Extensions, Request};
use common::{PYTHON, Reply, find_uv, http, python_version};
use http_body_util::BodyExt;
use openseat_ext_connect::InnerApi;
use openseat_hub::api::Ctx;
use openseat_hub::ext::{CONNECT, InnerClient};
use openseat_hub::state::App;
use openseat_hub::{api, listener, startup};
use openseat_store::model::ServerRole;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSWORD: &str = "a password of the test";
const PYLOCK: &str = include_str!("../../openseat-exec/tests/fixtures/pylock/pylock.toml");
const FIXTURES: &str = "../openseat-ext-connect/tests/fixtures";
/// A guid no space has.
const RANDOM_GUID: &str = "0193a5b0-0000-7000-8000-0000000000ff";
/// The text of every not-found answer of the extension.
const NOT_FOUND: &str = "request.not_found: The requested object does not exist, or you may not \
                         see it.";
/// A FastAPI application that shows what it was given: the Connect
/// identity header, the names of Connect's variables, and a secret.
const SHOWING_APP: &str = "import os\n\
from fastapi import FastAPI, Request\n\
app = FastAPI()\n\
@app.get('/')\n\
def root(request: Request):\n    \
    names = ('POSIT_PRODUCT', 'RSTUDIO_PRODUCT')\n    \
    return {\n        \
        'credentials': request.headers.get('rstudio-connect-credentials'),\n        \
        'shiny': request.headers.get('shiny-server-credentials'),\n        \
        'connect_env': sorted(k for k in os.environ if k.startswith('CONNECT_') or k in names),\n        \
        'setting': os.environ.get('MY_SETTING'),\n    \
    }\n";

/// What the uv of a test is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Uv {
    /// `pip compile` writes a recorded lockfile; everything else fails.
    StandIn,
    /// As [`Uv::StandIn`], after `pip compile` waited 30 seconds.
    Slow,
    /// The real uv on the `PATH`.
    Real,
}

struct World {
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    _stop: tokio::sync::watch::Sender<bool>,
    /// Tokens from a sign-in of two publishers.
    pat: String,
    bob: String,
}

/// A password exchanged for a token, replacing the one-time password.
async fn token_for(app: &App, user: &str, otp: &str, admin: bool) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: user.to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin,
        provider: None,
    };
    let refused = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(refused.detail.unwrap()).unwrap();
    app.auth
        .change_password_with_token(&change.change_token, PASSWORD, Some(client))
        .await
        .unwrap();
    request.password = PASSWORD.to_owned();
    app.auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token
}

/// A stand-in for uv: `pip compile` writes the recorded `pylock.toml`,
/// after `delay` seconds; anything else fails, so that nothing is
/// installed.
fn fake_uv(dir: &Path, delay: u32) -> PathBuf {
    let lock = dir.join("recorded.pylock.toml");
    std::fs::write(&lock, PYLOCK).unwrap();
    let script = dir.join("uv");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --version ]; then echo 'uv 0.0.0-test'; exit 0; fi\n\
             [ \"$1 $2\" = \"pip compile\" ] || {{ echo \"not in this test: $1 $2\" >&2; exit 3; }}\n\
             sleep {delay}\n\
             for a in \"$@\"; do if [ \"$prev\" = -o ]; then cp {} \"$a\"; fi; prev=$a; done\n",
            lock.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// R as the Hub lists it: its version and the path of `R`.
fn find_r() -> Option<(String, PathBuf)> {
    let home = Command::new("R").arg("RHOME").output().ok()?;
    let home = PathBuf::from(String::from_utf8(home.stdout).ok()?.trim());
    let r = home.join("bin/R");
    let version = Command::new(&r)
        .args(["--vanilla", "-s", "-e", "cat(as.character(getRversion()))"])
        .output()
        .ok()?;
    let version = String::from_utf8(version.stdout).ok()?.trim().to_owned();
    (!version.is_empty() && home.join("bin/Rscript").is_file()).then_some((version, r))
}

/// The R part of a Hub's configuration. With
/// `OPENSEAT_TEST_R_REPOSITORY` (an https URL of a Package Manager
/// repository) packages are restored from it; without, from an address
/// where nothing answers, so that a deployment ends in `restore`.
fn r_config(version: &str, r: &Path) -> String {
    let interpreter = format!(
        "[[interpreters.r]]\nversion = \"{version}\"\npath = \"{}\"\n",
        r.display()
    );
    let Ok(repository) = std::env::var(R_REPOSITORY) else {
        return format!("{interpreter}[repositories]\nr = \"https://127.0.0.1/cran\"\n");
    };
    let host = repository
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("{R_REPOSITORY} must be an https URL"))
        .to_owned();
    let platform = std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VERSION_CODENAME="))
        .map_or_else(|| "noble".to_owned(), |n| n.trim_matches('"').to_owned());
    format!(
        "{interpreter}[repositories]\nr = \"{repository}\"\nr_platform = \"{platform}\"\n\
         allowed_hosts = [\"{host}\", \"rspm-sync.rstudio.com\"]\n"
    )
}

/// Names a repository to restore R packages from; see [`r_config`].
const R_REPOSITORY: &str = "OPENSEAT_TEST_R_REPOSITORY";

impl World {
    fn start(uv: Uv) -> World {
        Self::start_with(uv, "")
    }

    /// A Hub with `extra` at the end of its configuration.
    fn start_with(uv: Uv, extra: &str) -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osd")
            .tempdir_in("/tmp")
            .unwrap();
        let uv = match uv {
            Uv::StandIn => fake_uv(dir.path(), 0),
            Uv::Slow => fake_uv(dir.path(), 30),
            Uv::Real => find_uv(),
        };
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [tools]\nuv = \"{1}\"\n\
             [[interpreters.python]]\nversion = \"{2}\"\npath = \"{PYTHON}\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
             [extensions.connect]\nenabled = true\n{extra}",
            dir.path().display(),
            uv.display(),
            python_version(),
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let (app, pat, bob) = runtime.block_on(async {
            let app = startup::build(config, None).await.unwrap();
            startup::recover(&app).await.unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            let admin = token_for(&app, "admin", &otp, true).await;
            let principal = app.auth.authenticate_bearer(&admin, None).await.unwrap();
            let mut tokens = Vec::new();
            for name in ["pat", "bob"] {
                let made = app
                    .auth
                    .create_user(&principal, name, None, ServerRole::Publisher)
                    .await
                    .unwrap();
                tokens.push(token_for(&app, name, &made.password, false).await);
            }
            let bob = tokens.pop().unwrap();
            let pat = tokens.pop().unwrap();
            (app, pat, bob)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        World {
            runtime,
            _dir: dir,
            port,
            app,
            _stop: stop,
            pat,
            bob,
        }
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let body = (!body.is_empty() || method == "POST").then_some(body);
        http(self.port, method, &self.host(), path, headers, body)
    }

    /// A request of the Hub's own API, as its CLI sends it.
    fn api(&self, method: &str, path: &str, token: &str, body: &[u8], kind: &str) -> Reply {
        let bearer = format!("Bearer {token}");
        self.send(
            method,
            path,
            &[("Authorization", &bearer), ("Content-Type", kind)],
            body,
        )
    }

    /// A request of Connect's clients, with `Authorization: Key` and a
    /// JSON body if there is one.
    fn connect(&self, method: &str, path: &str, key: &str, body: &str) -> Reply {
        let header = format!("Key {key}");
        let mut headers = vec![("Authorization", header.as_str())];
        if !body.is_empty() {
            headers.push(("Content-Type", "application/json"));
        }
        self.send(method, path, &headers, body.as_bytes())
    }

    /// A Connect-form token of the user of `token`, with `scopes`.
    fn key(&self, token: &str, scopes: Option<&str>) -> String {
        let body = match scopes {
            Some(scopes) => format!(r#"{{"label":"k","form":"connect","scopes":{scopes}}}"#),
            None => r#"{"label":"k","form":"connect"}"#.to_owned(),
        };
        let made = self.api(
            "POST",
            "/api/v1/tokens",
            token,
            body.as_bytes(),
            "application/json",
        );
        assert_eq!(made.status, 201, "{}", made.text());
        made.json()["value"].as_str().unwrap().to_owned()
    }

    /// Creates content with `key`; its guid.
    fn create(&self, key: &str, name: &str) -> String {
        let made = self.connect(
            "POST",
            "/__api__/v1/content",
            key,
            &json!({ "name": name }).to_string(),
        );
        assert_eq!(made.status, 200, "{}", made.text());
        made.json()["guid"].as_str().unwrap().to_owned()
    }

    /// Uploads `archive` as R does: `Content-Type: application/x-gzip` and
    /// a `Content-Length`.
    fn upload(&self, key: &str, guid: &str, archive: &[u8]) -> Reply {
        let header = format!("Key {key}");
        self.send(
            "POST",
            &format!("/__api__/v1/content/{guid}/bundles"),
            &[
                ("Authorization", &header),
                ("Content-Type", "application/x-gzip"),
            ],
            archive,
        )
    }

    /// Uploads `archive` as `rsconnect-python` does: chunked, without a
    /// `Content-Type`, in pieces of `piece` bytes.
    fn upload_chunked(&self, key: &str, guid: &str, archive: &[u8], piece: usize) -> Reply {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let head = format!(
            "POST /__api__/v1/content/{guid}/bundles HTTP/1.1\r\nHost: {}\r\n\
             Authorization: Key {key}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            self.host()
        );
        stream.write_all(head.as_bytes()).unwrap();
        for chunk in archive.chunks(piece) {
            // The Hub may refuse before the end; what it says is read below.
            if stream
                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .and_then(|()| stream.write_all(chunk))
                .and_then(|()| stream.write_all(b"\r\n"))
                .is_err()
            {
                break;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let chunked = head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked");
        let body = if chunked {
            dechunk(body)
        } else {
            body.to_owned()
        };
        Reply {
            status,
            headers: Vec::new(),
            body: body.into_bytes(),
        }
    }

    /// Deploys the uploaded bundle `bundle` to `guid`; the task id.
    fn deploy(&self, key: &str, guid: &str, bundle: &str) -> String {
        let reply = self.connect(
            "POST",
            &format!("/__api__/v1/content/{guid}/deploy"),
            key,
            &json!({ "bundle_id": bundle }).to_string(),
        );
        assert_eq!(reply.status, 202, "{}", reply.text());
        reply.json()["task_id"].as_str().unwrap().to_owned()
    }

    /// Uploads and deploys `archive` to `guid`; the task id.
    fn publish(&self, key: &str, guid: &str, archive: &[u8]) -> String {
        let uploaded = self.upload(key, guid, archive);
        assert_eq!(uploaded.status, 200, "{}", uploaded.text());
        let bundle = uploaded.json()["id"].as_str().unwrap().to_owned();
        self.deploy(key, guid, &bundle)
    }

    /// Polls a task as R and Python do, `first` from the last answer's
    /// `last` and `wait=1`, until it has finished; the last answer and
    /// every line in the order they came. No line comes twice.
    fn follow(&self, key: &str, task: &str, limit: Duration) -> (Value, Vec<String>) {
        self.poll_to_end(key, task, limit, true)
    }

    /// Polls a task until it has finished: with `wait=1` as R and Python
    /// do, or, as Publisher does, with `first` alone every 500 ms.
    fn poll_to_end(
        &self,
        key: &str,
        task: &str,
        limit: Duration,
        wait: bool,
    ) -> (Value, Vec<String>) {
        let deadline = Instant::now() + limit;
        let mut lines = Vec::new();
        let mut first: Option<u64> = None;
        loop {
            if !wait && first.is_some() {
                std::thread::sleep(Duration::from_millis(500));
            }
            let path = match (first, wait) {
                (None, true) => format!("/__api__/v1/tasks/{task}?wait=1"),
                (Some(n), true) => format!("/__api__/v1/tasks/{task}?first={n}&wait=1"),
                (n, false) => format!("/__api__/v1/tasks/{task}?first={}", n.unwrap_or(0)),
            };
            let reply = self.connect("GET", &path, key, "");
            assert_eq!(reply.status, 200, "{}", reply.text());
            let answer = reply.json();
            assert_eq!(answer["id"], task);
            assert!(answer["result"].is_null());
            for line in answer["output"].as_array().unwrap() {
                lines.push(line.as_str().unwrap().to_owned());
            }
            let last = answer["last"].as_u64().unwrap();
            assert_eq!(last as usize, lines.len(), "{answer}");
            first = Some(last);
            if answer["finished"] == true {
                return (answer, lines);
            }
            assert_eq!(answer["code"], 0, "{answer}");
            assert_eq!(answer["error"], "", "{answer}");
            assert!(
                Instant::now() < deadline,
                "the task did not end: {}",
                lines.join("\n")
            );
        }
    }

    /// One poll of a task, and how long it took.
    fn poll(&self, key: &str, task: &str, query: &str) -> (Value, Duration) {
        let asked = Instant::now();
        let reply = self.connect("GET", &format!("/__api__/v1/tasks/{task}?{query}"), key, "");
        let took = asked.elapsed();
        assert_eq!(reply.status, 200, "{query}: {}", reply.text());
        (reply.json(), took)
    }

    /// The id of the user `name`.
    fn app_user(&self, name: &str) -> openseat_types::id::UserId {
        use openseat_store::repo::UserRepo;
        self.runtime
            .block_on(self.app.store.user_by_name(name))
            .unwrap()
            .unwrap()
            .id
    }

    /// The Hub's own view of a deployment once it has ended.
    fn ended(&self, task: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let shown = self
                .api(
                    "GET",
                    &format!("/api/v1/deployments/{task}"),
                    &self.pat,
                    b"",
                    "application/json",
                )
                .json();
            if matches!(
                shown["state"].as_str().unwrap_or_default(),
                "succeeded" | "failed" | "cancelled"
            ) {
                return shown;
            }
            assert!(Instant::now() < deadline, "the deployment did not end");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Sends a request with a body of `body` and `Content-Length`, going on
    /// if the Hub stops reading, and reads what it answers.
    fn send_all(&self, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.host(),
            body.len()
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        // As a client that sends its whole body before it reads.
        let _ = stream.write_all(body);
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let body = if head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            dechunk(body)
        } else {
            body.to_owned()
        };
        Reply {
            status,
            headers: Vec::new(),
            body: body.into_bytes(),
        }
    }

    /// The whole output of a task, from its first line.
    fn output(&self, key: &str, task: &str) -> Vec<String> {
        let reply = self.connect("GET", &format!("/__api__/v1/tasks/{task}?first=0"), key, "");
        assert_eq!(reply.status, 200, "{}", reply.text());
        serde_json::from_value(reply.json()["output"].clone()).unwrap()
    }

    /// The Hub's own view of the space with id `guid`.
    fn space(&self, token: &str, guid: &str) -> Value {
        let list = self.api(
            "GET",
            &format!("/api/v1/spaces?id={guid}"),
            token,
            b"",
            "application/json",
        );
        assert_eq!(list.status, 200, "{}", list.text());
        list.json()["items"][0].clone()
    }
}

/// The body of a chunked answer.
fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some((size, after)) = rest.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size.trim(), 16) else {
            return body.to_owned();
        };
        if size == 0 || after.len() < size {
            break;
        }
        out.push_str(&after[..size]);
        rest = after[size..].trim_start_matches("\r\n");
    }
    out
}

/// A gzip-compressed tar archive of `files`, each under `./` as R writes
/// them.
fn tar_gz(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("./{name}"), bytes.as_slice())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// The files of a recorded bundle of `crates/openseat-ext-connect`.
fn fixture_files(name: &str) -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURES)
        .join(name);
    let members = std::fs::read_to_string(dir.join("members.txt")).unwrap();
    members
        .lines()
        .map(|m| m.trim_start_matches("./"))
        .filter(|m| !m.is_empty() && !m.ends_with('/'))
        .map(|m| {
            let bytes = std::fs::read(dir.join("archive").join(m)).unwrap();
            (m.to_owned(), bytes)
        })
        .collect()
}

/// The recorded bundle `name`, with some files replaced.
fn archive(name: &str, replaced: &[(&str, &[u8])]) -> Vec<u8> {
    let mut files = fixture_files(name);
    for (path, bytes) in replaced {
        match files.iter_mut().find(|(p, _)| p == path) {
            Some(file) => file.1 = bytes.to_vec(),
            None => files.push(((*path).to_owned(), bytes.to_vec())),
        }
    }
    tar_gz(&files)
}

/// Requirements of a FastAPI application, pinned to the versions of the
/// Hub's own fixture so that a release on the index does not change the
/// test. `opentelemetry-api` is pinned below 1.46.0 because of a bug of
/// the two upstream projects: FastAPI 0.165.x calls
/// `opentelemetry._logs.get_logger(name, version, provider, ...)` with
/// positional arguments, which opentelemetry-api 1.46.0 no longer takes
/// (its log API moved to `opentelemetry.logs`, and the proxy provider
/// FastAPI checks for moved with it), so every request of the application
/// fails with `TypeError: get_logger() takes 1 positional argument` and it
/// never becomes ready. With today's releases unpinned, the recorded
/// bundle fails to start for that reason; see
/// `the_recorded_bundle_unpinned_is_reported`.
const REQUIREMENTS: &str = "fastapi==0.165.0\nuvicorn==0.55.0\nopentelemetry-api==1.45.2\n";

/// As [`REQUIREMENTS`], without `uvicorn`, as Connect's bundles are: the
/// conversion adds it.
const REQUIREMENTS_WITHOUT_SERVER: &str = "fastapi==0.165.0\nopentelemetry-api==1.45.2\n";

/// The recorded FastAPI bundle with `requirements`.
fn fastapi_archive(app: &str, requirements: &str) -> Vec<u8> {
    archive(
        "py-fastapi",
        &[
            ("requirements.txt", requirements.as_bytes()),
            ("app.py", app.as_bytes()),
        ],
    )
}

/// `X-Content-Checksum` of a body, as Publisher sends it: the base64 of
/// its MD5.
fn content_checksum(body: &[u8]) -> String {
    use base64::Engine;
    let mut md5sum = Command::new("md5sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("md5sum runs");
    md5sum.stdin.take().unwrap().write_all(body).unwrap();
    let out = md5sum.wait_with_output().unwrap();
    let hex = String::from_utf8(out.stdout).unwrap();
    let bytes: Vec<u8> = (0..32)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The recorded FastAPI bundle, its mode changed to `mode`.
fn archive_of_mode(mode: &str) -> Vec<u8> {
    let files = fixture_files("py-fastapi");
    let manifest = &files.iter().find(|(p, _)| p == "manifest.json").unwrap().1;
    let mut manifest: Value = serde_json::from_slice(manifest).unwrap();
    manifest["metadata"]["appmode"] = json!(mode);
    archive(
        "py-fastapi",
        &[("manifest.json", manifest.to_string().as_bytes())],
    )
}

#[track_caller]
fn connect_refusal(reply: &Reply, status: u16, text_start: &str) -> String {
    assert_eq!(reply.status, status, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["code"], 1, "{body}");
    let text = body["error"].as_str().unwrap().to_owned();
    assert!(text.starts_with(text_start), "{text}");
    assert!(body["payload"].is_null());
    text
}

#[track_caller]
fn not_found(reply: &Reply, what: &str) {
    assert_eq!(reply.status, 404, "{what}: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"code": 4, "error": NOT_FOUND, "payload": null}),
        "{what}"
    );
}

#[test]
fn a_bundle_is_uploaded_deployed_and_followed_to_its_end() {
    let w = World::start(Uv::StandIn);
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "fastapi");
    let bundle = archive("py-fastapi", &[]);

    // Python's upload: chunked, no `Content-Type`.
    let uploaded = w.upload_chunked(&key, &guid, &bundle, 100);
    assert_eq!(uploaded.status, 200, "{}", uploaded.text());
    let held = uploaded.json();
    assert!(
        held["id"]
            .as_str()
            .unwrap()
            .parse::<openseat_types::id::ForeignBundleId>()
            .is_ok()
    );
    assert_eq!(held["content_guid"], guid.as_str());
    assert_eq!(held["size"], bundle.len());
    assert!(held["created_time"].is_string());
    // R's upload replaces it.
    let uploaded = w.upload(&key, &guid, &bundle);
    assert_eq!(uploaded.status, 200, "{}", uploaded.text());
    let bundle_id = uploaded.json()["id"].as_str().unwrap().to_owned();

    let task = w.deploy(&key, &guid, &bundle_id);
    // The deployment keeps the space's settings (C5).
    let deployment = w.api(
        "GET",
        &format!("/api/v1/deployments/{task}"),
        &w.pat,
        b"",
        "application/json",
    );
    assert_eq!(deployment.status, 200, "{}", deployment.text());
    assert_eq!(deployment.json()["keep_settings"], true);
    assert_eq!(deployment.json()["foreign_bundle_id"], bundle_id.as_str());

    let (end, lines) = w.follow(&key, &task, Duration::from_secs(300));
    let all = lines.join("\n");
    // The stand-in uv chose a lockfile without the application's server,
    // and installs nothing: past the conversion, the plan or the restore
    // fails.
    assert_eq!(end["finished"], true);
    assert_eq!(end["code"], 1, "{end}");
    let error = end["error"].as_str().unwrap();
    assert!(
        error.starts_with("restore.") || error.contains(':'),
        "{error}"
    );
    assert!(
        lines[0].starts_with("Deploying to space `fastapi`"),
        "{all}"
    );
    assert_eq!(lines[1], "[convert] started", "{all}");
    assert!(
        all.contains("Connect bundle of mode `python-fastapi`"),
        "{all}"
    );
    assert!(
        all.contains("package versions for requirements.txt are chosen today"),
        "{all}"
    );
    assert!(all.contains("[convert] done in "), "{all}");
    assert!(all.contains("[plan] started"), "{all}");
    assert!(
        all.contains("[plan] failed") || all.contains("[restore] failed"),
        "{all}"
    );
    let tail = &lines[lines.len() - 2..];
    assert_eq!(tail[0], format!("The deployment failed: {error}"), "{all}");
    assert_eq!(
        tail[1],
        format!("Its log on the Hub: {}/auth/spaces/{guid}/logs", w.origin())
    );
    // Polled from the start, the task has the same lines.
    assert_eq!(w.output(&key, &task), lines);
    // A finished task polled past its end has no more lines.
    let past = w.connect(
        "GET",
        &format!("/__api__/v1/tasks/{task}?first={}&wait=5", lines.len()),
        &key,
        "",
    );
    assert_eq!(past.json()["output"], json!([]));
    assert_eq!(past.json()["last"], lines.len());
    // The held archive was consumed: deploying it again is not found.
    not_found(
        &w.connect(
            "POST",
            &format!("/__api__/v1/content/{guid}/deploy"),
            &key,
            &json!({ "bundle_id": bundle_id }).to_string(),
        ),
        "a consumed bundle",
    );
    // The space took the type of the bundle's mode... only at a success:
    // after this failure it has none, and says `unknown`.
    let item = w.connect("GET", &format!("/__api__/v1/content/{guid}"), &key, "");
    assert_eq!(item.json()["app_mode"], "unknown");
}

#[test]
fn a_mode_without_a_type_fails_at_once_and_says_which_modes_work() {
    let w = World::start(Uv::StandIn);
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "dash-app");
    let task = w.publish(&key, &guid, &archive_of_mode("python-dash"));
    let (end, lines) = w.follow(&key, &task, Duration::from_secs(60));
    assert_eq!(end["code"], 1);
    let error = end["error"].as_str().unwrap();
    assert!(error.starts_with("connect.mode_unsupported: "), "{error}");
    for mode in ["python-dash", "shiny", "python-fastapi", "python-streamlit"] {
        assert!(error.contains(mode), "{mode}: {error}");
    }
    let all = lines.join("\n");
    assert!(all.contains("[convert] failed"), "{all}");
    assert!(!all.contains("[plan]"), "{all}");
    // The space exists, without a type.
    let space = w.space(&w.pat, &guid);
    assert_eq!(space["type"], "", "{space}");
}

#[test]
fn uploads_that_are_not_a_plain_gzip_archive_are_refused() {
    let w = World::start_with(Uv::StandIn, "[limits]\nbundle_size = \"64KiB\"\n");
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "refusals");
    let header = format!("Key {key}");
    let path = format!("/__api__/v1/content/{guid}/bundles");

    // A form, as `--metadata` sends it (C15).
    let form = w.send(
        "POST",
        &path,
        &[
            ("Authorization", &header),
            ("Content-Type", "multipart/form-data; boundary=b"),
        ],
        b"--b\r\nContent-Disposition: form-data; name=\"archive\"\r\n\r\nx\r\n--b--\r\n",
    );
    let text = connect_refusal(&form, 400, "connect.upload_unsupported: ");
    assert!(text.contains("--metadata"), "{text}");
    // Not gzip.
    let zip = w.upload(&key, &guid, b"PK\x03\x04 not a tar");
    connect_refusal(&zip, 400, "request.invalid: The bundle must be a gzip");
    connect_refusal(&w.upload(&key, &guid, b""), 400, "request.invalid:");
    // Larger than `limits.bundle_size`: by its length, and chunked.
    let mut big = vec![0x1f, 0x8b];
    big.extend(std::iter::repeat_n(7u8, 100 * 1024));
    let refused = w.upload(&key, &guid, &big);
    assert!(
        (400..500).contains(&refused.status),
        "{} {}",
        refused.status,
        refused.text()
    );
    assert!(
        refused.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("deploy.bundle_rejected:")
    );
    let refused = w.upload_chunked(&key, &guid, &big, 8 * 1024);
    assert!(
        (400..500).contains(&refused.status),
        "{} {}",
        refused.status,
        refused.text()
    );
    // A client that sends a body of a few megabytes before it reads gets
    // the refusal, not a reset: before the body is read (not gzip, too
    // large by its length), from the extension and from the Hub.
    let mut zip = b"PK\x03\x04".to_vec();
    zip.resize(4 << 20, 7);
    let headers = [
        ("Authorization", header.as_str()),
        ("Content-Type", "application/zip"),
    ];
    let refused = w.send_all(&path, &headers, &zip);
    connect_refusal(&refused, 400, "request.invalid: The bundle must be a gzip");
    let mut large = vec![0x1f, 0x8b];
    large.resize(4 << 20, 7);
    let refused = w.send_all(&path, &headers, &large);
    assert!(
        refused.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("deploy.bundle_rejected:"),
        "{}",
        refused.text()
    );
    let bearer = format!("Bearer {}", w.pat);
    let refused = w.send_all(
        "/api/v1/spaces/refusals/foreign-bundles?format=connect",
        &[("Authorization", bearer.as_str())],
        &large,
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert_eq!(refused.json()["code"], "deploy.bundle_rejected");
    // A gzip that is not an archive is refused by the Hub's check.
    let refused = w.upload(&key, &guid, &[0x1f, 0x8b, 0, 1, 2, 3]);
    assert!((400..500).contains(&refused.status), "{}", refused.text());
    // Nothing of these was held: a deploy has nothing to name.
    let missing = w.connect(
        "POST",
        &format!("/__api__/v1/content/{guid}/deploy"),
        &key,
        r#"{"bundle_id": null}"#,
    );
    connect_refusal(&missing, 400, "request.invalid:");
    // A draft (C15), and a malformed body.
    let uploaded = w.upload(&key, &guid, &archive("py-fastapi", &[]));
    let bundle = uploaded.json()["id"].as_str().unwrap().to_owned();
    let draft = w.connect(
        "POST",
        &format!("/__api__/v1/content/{guid}/deploy"),
        &key,
        &json!({ "bundle_id": bundle, "activate": false }).to_string(),
    );
    let text = connect_refusal(&draft, 400, "connect.draft_unsupported: ");
    assert!(text.contains("--draft"), "{text}");
    connect_refusal(
        &w.connect(
            "POST",
            &format!("/__api__/v1/content/{guid}/deploy"),
            &key,
            "[1]",
        ),
        400,
        "request.invalid:",
    );
    // `activate: true` deploys.
    let accepted = w.connect(
        "POST",
        &format!("/__api__/v1/content/{guid}/deploy"),
        &key,
        &json!({ "bundle_id": bundle, "activate": true }).to_string(),
    );
    assert_eq!(accepted.status, 202, "{}", accepted.text());
}

/// Opens an upload that sends its first two bytes, gzip's, and then
/// nothing: through the extension (chunked, as Python sends), or straight
/// to the Hub's route with `Content-Length`.
fn stalled_upload(w: &World, path: &str, authorization: &str) -> std::net::TcpStream {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", w.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(150)))
        .unwrap();
    let chunked = path.starts_with("/__api__/");
    let framing = if chunked {
        "Transfer-Encoding: chunked".to_owned()
    } else {
        "Content-Length: 100000".to_owned()
    };
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: {authorization}\r\n{framing}\r\n\
         Connection: close\r\n\r\n",
        w.host()
    );
    stream.write_all(head.as_bytes()).unwrap();
    if chunked {
        stream.write_all(b"2\r\n\x1f\x8b\r\n").unwrap();
    } else {
        stream.write_all(b"\x1f\x8b").unwrap();
    }
    stream
}

/// The status and body of the answer on a stalled upload.
fn answer_of(mut stream: std::net::TcpStream) -> (u16, Value) {
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_owned()
    };
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// Uploads are bounded by the Hub, for a token of the Hub's own as for a
/// Connect key: two of one user at once, and none under the least pace
/// in a window after its first. The window is shortened to 3 seconds from
/// a minute, so that the test takes seconds.
#[test]
fn uploads_are_bounded_per_user_and_in_time() {
    let w = World::start(Uv::StandIn);
    let limits = w.app.held_uploads.limits();
    w.app
        .held_uploads
        .set_limits(openseat_hub::api::uploads::UploadLimits {
            window: Duration::from_secs(3),
            ..limits
        });
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "bounded");
    let path = format!("/__api__/v1/content/{guid}/bundles");
    let connect_key = format!("Key {key}");
    let held = [
        stalled_upload(&w, &path, &connect_key),
        stalled_upload(&w, &path, &connect_key),
    ];
    let pat = w.app_user("pat");
    let deadline = Instant::now() + Duration::from_secs(10);
    while w.app.held_uploads.count(pat).0 < 2 {
        assert!(
            Instant::now() < deadline,
            "the uploads did not reach the Hub"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // A third, through the extension and straight to the Hub, is refused,
    // and a client that sends the whole body first reads why.
    let mut body = vec![0x1f, 0x8b];
    body.resize(3 << 20, 1);
    let refused = w.send_all(&path, &[("Authorization", connect_key.as_str())], &body);
    connect_refusal(&refused, 429, "auth.throttled: ");
    let bearer = format!("Bearer {}", w.pat);
    let refused = w.send_all(
        "/api/v1/spaces/bounded/foreign-bundles?format=connect",
        &[("Authorization", bearer.as_str())],
        &body,
    );
    assert_eq!(refused.status, 429, "{}", refused.text());
    assert_eq!(refused.json()["code"], "auth.throttled");
    // Another user's upload straight to the Hub, which stalls too.
    let made = w.api(
        "POST",
        "/api/v1/spaces",
        &w.bob,
        br#"{"name": "bobs-space"}"#,
        "application/json",
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let bob = format!("Bearer {}", w.bob);
    let direct = stalled_upload(
        &w,
        "/api/v1/spaces/bobs-space/foreign-bundles?format=connect",
        &bob,
    );
    // A window without bytes after the first: `408`, through the extension
    // too, and the places are given back.
    let started = Instant::now();
    let [first, second] = held;
    for stream in [first, second] {
        let (status, body) = answer_of(stream);
        assert_eq!(status, 408, "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .starts_with("request.timeout: "),
            "{body}"
        );
    }
    let (status, body) = answer_of(direct);
    assert_eq!(status, 408, "{body}");
    assert_eq!(body["code"], "request.timeout");
    assert!(started.elapsed() < Duration::from_secs(30));
    // The places are given back when the threads that checked the
    // archives have ended, a moment after the answers.
    let deadline = Instant::now() + Duration::from_secs(10);
    while w.app.held_uploads.count(pat) != (0, 0) {
        assert!(Instant::now() < deadline, "the places were not given back");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn nobody_uploads_deploys_or_follows_content_they_may_not_deploy() {
    let w = World::start(Uv::StandIn);
    let pat = w.key(&w.pat, None);
    let bob = w.key(&w.bob, None);
    let guid = w.create(&pat, "pats-app");
    let bundle = archive("py-fastapi", &[]);
    let uploaded = w.upload(&pat, &guid, &bundle);
    let held = uploaded.json()["id"].as_str().unwrap().to_owned();
    let task = w.deploy(&pat, &guid, &held);

    // A space made with the Hub's own tools, and a deployment of it.
    let made = w.api(
        "POST",
        "/api/v1/spaces",
        &w.pat,
        br#"{"name": "hub-made"}"#,
        "application/json",
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let hub_guid = made.json()["id"].as_str().unwrap().to_owned();
    let reply = w.api(
        "POST",
        "/api/v1/spaces/hub-made/foreign-bundles?format=connect",
        &w.pat,
        &bundle,
        "application/gzip",
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    let body = json!({ "foreign_bundle_id": reply.json()["id"] }).to_string();
    let reply = w.api(
        "POST",
        "/api/v1/spaces/hub-made/deployments",
        &w.pat,
        body.as_bytes(),
        "application/json",
    );
    assert_eq!(reply.status, 202, "{}", reply.text());
    let hub_task = reply.json()["id"].as_str().unwrap().to_owned();

    for (who, key, guid) in [
        ("bob on pat's", &bob, guid.as_str()),
        ("a Hub-made space", &pat, hub_guid.as_str()),
        ("a random guid", &pat, RANDOM_GUID),
        ("a malformed guid", &pat, "not-a-guid"),
    ] {
        not_found(&w.upload(key, guid, &bundle), &format!("{who} upload"));
        not_found(
            &w.connect(
                "POST",
                &format!("/__api__/v1/content/{guid}/deploy"),
                key,
                &json!({ "bundle_id": held }).to_string(),
            ),
            &format!("{who} deploy"),
        );
    }
    for (who, key, task) in [
        ("bob on pat's task", &bob, task.as_str()),
        ("a Hub-made space's task", &pat, hub_task.as_str()),
        ("a random task", &pat, RANDOM_GUID),
        ("a malformed task", &pat, "8f15b689bfb446f0"),
    ] {
        not_found(
            &w.connect("GET", &format!("/__api__/v1/tasks/{task}?wait=1"), key, ""),
            who,
        );
    }
    // Bob cannot deploy pat's held bundle into his own content either.
    let bobs = w.create(&bob, "bobs-app");
    let uploaded = w.upload(&pat, &guid, &bundle);
    let pats_bundle = uploaded.json()["id"].as_str().unwrap().to_owned();
    not_found(
        &w.connect(
            "POST",
            &format!("/__api__/v1/content/{bobs}/deploy"),
            &bob,
            &json!({ "bundle_id": pats_bundle }).to_string(),
        ),
        "another's bundle",
    );
    // Without a key, every one of them is `401`.
    for (method, path) in [
        ("POST", format!("/__api__/v1/content/{guid}/bundles")),
        ("POST", format!("/__api__/v1/content/{guid}/deploy")),
        ("GET", format!("/__api__/v1/tasks/{task}")),
    ] {
        let reply = w.send(method, &path, &[], b"");
        assert_eq!(reply.status, 401, "{method} {path}");
        assert_eq!(reply.json()["code"], 30);
    }
}

#[test]
fn a_key_for_one_space_uploads_and_deploys_only_there() {
    let w = World::start(Uv::StandIn);
    let full = w.key(&w.pat, None);
    let other = w.create(&full, "other-app");
    let scoped = w.key(&w.pat, Some(r#"["read","deploy:scoped"]"#));
    let guid = w.create(&scoped, "scoped");
    let bundle = archive("py-fastapi", &[]);
    let task = w.publish(&scoped, &guid, &bundle);
    let (end, _) = w.follow(&scoped, &task, Duration::from_secs(300));
    assert_eq!(end["finished"], true);
    // On another space of its user: `403` carrying `auth.forbidden`.
    connect_refusal(&w.upload(&scoped, &other, &bundle), 403, "auth.forbidden:");
    let uploaded = w.upload(&full, &other, &bundle);
    let held = uploaded.json()["id"].as_str().unwrap().to_owned();
    connect_refusal(
        &w.connect(
            "POST",
            &format!("/__api__/v1/content/{other}/deploy"),
            &scoped,
            &json!({ "bundle_id": held }).to_string(),
        ),
        403,
        "auth.forbidden:",
    );
    // A `read` token of the Hub's own form can neither upload nor deploy.
    let read = w.api(
        "POST",
        "/api/v1/tokens",
        &w.pat,
        br#"{"label":"r","scopes":["read"]}"#,
        "application/json",
    );
    assert_eq!(read.status, 201, "{}", read.text());
    let read = read.json()["value"].as_str().unwrap().to_owned();
    connect_refusal(&w.upload(&read, &other, &bundle), 403, "auth.forbidden:");
}

#[test]
fn a_task_waits_for_new_lines_but_never_longer_than_twenty_seconds() {
    let w = World::start(Uv::Slow);
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "slow");
    let task = w.publish(&key, &guid, &archive("py-fastapi", &[]));
    // The resolution waits 30 seconds: the task has stopped at its
    // `convert` lines.
    let mut last = 0;
    let started = Instant::now();
    loop {
        let reply = w.connect(
            "GET",
            &format!("/__api__/v1/tasks/{task}?first={last}&wait=1"),
            &key,
            "",
        );
        let answer = reply.json();
        let new = answer["last"].as_u64().unwrap();
        if new == last {
            break;
        }
        last = new;
        assert!(started.elapsed() < Duration::from_secs(20));
    }
    // Each later poll with nothing new waits about the second it asks,
    // and not less.
    for _ in 0..3 {
        let (answer, took) = w.poll(&key, &task, &format!("first={last}&wait=1"));
        assert_eq!(answer["output"], json!([]), "{answer}");
        assert_eq!(answer["last"], last);
        assert!(
            took >= Duration::from_millis(900) && took < Duration::from_secs(4),
            "{took:?}"
        );
    }
    // Without `wait`, a poll answers at once.
    let (answer, took) = w.poll(&key, &task, &format!("first={last}"));
    assert_eq!(answer["finished"], false);
    assert!(took < Duration::from_millis(900), "{took:?}");
    let asked = Instant::now();
    let reply = w.connect(
        "GET",
        &format!("/__api__/v1/tasks/{task}?first={last}&wait=3"),
        &key,
        "",
    );
    let took = asked.elapsed();
    assert_eq!(reply.json()["finished"], false);
    assert!(
        took >= Duration::from_millis(2500) && took < Duration::from_secs(6),
        "{took:?}"
    );
    // `wait=60` is held for twenty seconds at most.
    let asked = Instant::now();
    let reply = w.connect(
        "GET",
        &format!("/__api__/v1/tasks/{task}?first={last}&wait=60"),
        &key,
        "",
    );
    let took = asked.elapsed();
    assert_eq!(reply.status, 200);
    assert!(took < Duration::from_secs(21), "{took:?}");
    // With every stream the user may follow taken, a poll cannot follow
    // the log: it waits out its `wait` all the same, and does not spin.
    let held: Vec<std::net::TcpStream> = (0..8)
        .map(|_| {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", w.port)).unwrap();
            let request = format!(
                "GET /api/v1/deployments/{task}/log?follow=true HTTP/1.1\r\nHost: {}\r\n\
                 Authorization: Bearer {}\r\n\r\n",
                w.host(),
                w.pat
            );
            stream.write_all(request.as_bytes()).unwrap();
            stream
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    while w.app.follows.count(w.app_user("pat")) < 8 {
        assert!(Instant::now() < deadline, "the streams were not followed");
        std::thread::sleep(Duration::from_millis(50));
    }
    let (answer, took) = w.poll(&key, &task, &format!("first={last}&wait=2"));
    assert_eq!(answer["finished"], false);
    assert!(
        took >= Duration::from_millis(1900) && took < Duration::from_secs(5),
        "{took:?}"
    );
    drop(held);
    // A deployment in its `convert` phase refuses a second, as stage 1
    // refuses a second deployment.
    let uploaded = w.upload(&key, &guid, &archive("py-fastapi", &[]));
    let held = uploaded.json()["id"].as_str().unwrap().to_owned();
    let second = w.connect(
        "POST",
        &format!("/__api__/v1/content/{guid}/deploy"),
        &key,
        &json!({ "bundle_id": held }).to_string(),
    );
    connect_refusal(&second, 409, "deploy.in_progress:");
    // Bad numbers are refused.
    for query in ["first=-1", "wait=x", "first=1.5"] {
        let reply = w.connect(
            "GET",
            &format!("/__api__/v1/tasks/{task}?{query}"),
            &key,
            "",
        );
        connect_refusal(&reply, 400, "request.invalid:");
    }
    // Cancelled, the task ends and says so; every line came once.
    let cancelled = w.api(
        "POST",
        &format!("/api/v1/deployments/{task}/cancel"),
        &w.pat,
        b"",
        "application/json",
    );
    assert_eq!(cancelled.status, 202, "{}", cancelled.text());
    let (end, lines) = w.follow(&key, &task, Duration::from_secs(120));
    assert_eq!(end["finished"], true);
    assert_eq!(end["code"], 1);
    let error = end["error"].as_str().unwrap();
    assert!(error.starts_with("deploy.cancelled: "), "{error}");
    assert!(!error.contains("pin the versions"), "{error}");
    assert_eq!(
        lines[lines.len() - 2],
        format!("The deployment failed: {error}")
    );
    assert_eq!(lines, w.output(&key, &task));
}

#[test]
fn a_task_ends_without_its_log_after_a_while_and_a_long_log_comes_in_pieces() {
    let w = World::start(Uv::StandIn);
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "pieces");
    let task = w.publish(&key, &guid, &archive("py-fastapi", &[]));
    w.ended(&task);
    let seen = Instant::now();
    let id: openseat_types::id::DeploymentId = task.parse().unwrap();
    let logs = w.app.deployer.logs();

    // The log is gone. For ten seconds after the end the task waits for
    // it, and a poll sleeps out its `wait` rather than answer at once.
    std::fs::remove_file(logs.path(id)).unwrap();
    let header = "Deploying to space `pieces` of True Open Seat Hub.";
    let (answer, took) = w.poll(&key, &task, "first=0&wait=2");
    if seen.elapsed() < Duration::from_secs(8) {
        assert_eq!(answer["finished"], false, "{answer}");
        assert_eq!(answer["output"], json!([header]));
        assert_eq!(answer["last"], 1);
        assert!(took >= Duration::from_millis(1900), "{took:?}");
    } else {
        eprintln!("NOTE: the machine was too slow to see the ten seconds after the end");
    }
    std::thread::sleep((seen + Duration::from_secs(11)).saturating_duration_since(Instant::now()));
    let (answer, _) = w.poll(&key, &task, "first=0");
    assert_eq!(answer["finished"], true, "{answer}");
    let output = answer["output"].as_array().unwrap();
    assert_eq!(output.len(), 3, "{answer}");
    assert_eq!(output[0], header);
    let error = answer["error"].as_str().unwrap();
    assert!(!error.is_empty());
    assert_eq!(output[1], format!("The deployment failed: {error}"));
    assert_eq!(answer["last"], 3);
    // Past the lines of a lost log, as a client is whose log was removed
    // after its last poll: nothing says where the end lines were, so they
    // begin where the client asks, and none is lost. (A client stops at
    // `finished`; one that asks again sees them again.)
    let (answer, _) = w.poll(&key, &task, "first=7&wait=1");
    assert_eq!(answer["finished"], true, "{answer}");
    let again = answer["output"].as_array().unwrap();
    assert_eq!(again.len(), 2, "{answer}");
    assert_eq!(again[0], output[1]);
    assert_eq!(answer["last"], 9);

    // A log longer than one poll answers: polled as Publisher polls, with
    // `first` and no `wait`, it comes in pieces and ends with its result.
    let log = w.runtime.block_on(logs.open(id)).unwrap();
    for n in 0..2500 {
        log.hub(&format!("line {n}"));
    }
    w.runtime.block_on(log.result(
        openseat_types::api::deployments::DeploymentState::Failed,
        None,
    ));
    logs.close(id);
    drop(log);
    let mut first = 0;
    let mut lines: Vec<String> = Vec::new();
    let mut polls = 0;
    loop {
        let (answer, took) = w.poll(&key, &task, &format!("first={first}"));
        polls += 1;
        assert!(took < Duration::from_secs(5), "{took:?}");
        let output = answer["output"].as_array().unwrap();
        assert!(output.len() <= 1001, "{}", output.len());
        lines.extend(output.iter().map(|l| l.as_str().unwrap().to_owned()));
        first = answer["last"].as_u64().unwrap();
        assert_eq!(first as usize, lines.len());
        if answer["finished"] == true {
            assert!(!answer["error"].as_str().unwrap().is_empty(), "{answer}");
            break;
        }
        assert!(!output.is_empty(), "a poll that is not the end has lines");
    }
    assert!(polls >= 3, "{polls}");
    assert_eq!(lines.len(), 1 + 2500 + 2);
    assert_eq!(lines[0], header);
    assert_eq!(lines[1], "line 0");
    assert_eq!(lines[2500], "line 2499");
    assert!(lines[2501].starts_with("The deployment failed: "));
    // Asked from a line past the end, the task has ended and has nothing.
    let (answer, _) = w.poll(&key, &task, "first=10000&wait=1");
    assert_eq!(answer["finished"], true, "{answer}");
    assert_eq!(answer["output"], json!([]));
    assert_eq!(answer["last"], 10000);
    // From a line near the end, the lines that follow it.
    let (answer, _) = w.poll(&key, &task, "first=2500");
    assert_eq!(answer["output"], json!(lines[2500..]));
}

/// Sends a request on the Hub's own API through the extension's client.
async fn inner(api: &InnerClient, method: &str, path: &str, token: &str) -> (u16, Value) {
    let mut outer = Extensions::new();
    outer.insert(Ctx {
        request_id: "outer-request".to_owned(),
        client: [203, 0, 113, 9].into(),
        https: true,
    });
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = api.call(&outer, request).await;
    let status = response.status().as_u16();
    // A followed log does not end by itself.
    let bytes = tokio::time::timeout(Duration::from_secs(2), response.into_body().collect())
        .await
        .map(|b| b.unwrap().to_bytes())
        .unwrap_or_default();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[test]
fn the_inner_requests_of_publishing_are_admitted_only_in_the_extension_s_form() {
    let w = World::start(Uv::StandIn);
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "inner-deploy");
    let task = w.publish(&key, &guid, &archive("py-fastapi", &[]));
    let client = InnerClient::new(api::router(Arc::clone(&w.app)), CONNECT);
    w.runtime.block_on(async {
        for (method, path) in [
            (
                "GET",
                "/api/v1/spaces?name=inner-deploy&role=collaborator&external=true&limit=200"
                    .to_owned(),
            ),
            ("GET", format!("/api/v1/deployments/{task}")),
            ("GET", format!("/api/v1/deployments/{task}/log")),
            ("GET", format!("/api/v1/deployments/{task}/log?follow=true")),
        ] {
            let (status, body) = inner(&client, method, &path, &w.pat).await;
            assert_eq!(status, 200, "{method} {path}: {body}");
        }
        for (method, path) in [
            ("GET", "/api/v1/spaces/inner-deploy/deployments".to_owned()),
            ("POST", format!("/api/v1/deployments/{task}/cancel")),
            ("GET", format!("/api/v1/deployments/{task}/log?after=1")),
            ("GET", format!("/api/v1/deployments/{task}?follow=true")),
            (
                "POST",
                "/api/v1/spaces/inner-deploy/foreign-bundles?format=connect&x=1".to_owned(),
            ),
            (
                "POST",
                "/api/v1/spaces/inner-deploy/foreign-bundles?format=connect&format=x".to_owned(),
            ),
            ("POST", "/api/v1/spaces/inner-deploy/bundles".to_owned()),
            (
                "POST",
                "/api/v1/spaces/inner-deploy/deployments?wait=true".to_owned(),
            ),
            ("GET", "/api/v1/spaces?name=a&name=b".to_owned()),
            ("GET", "/api/v1/spaces?q=inner-deploy".to_owned()),
            ("GET", "/api/v1/versions".to_owned()),
        ] {
            let (status, body) = inner(&client, method, &path, &w.pat).await;
            assert_eq!(status, 403, "{method} {path}: {body}");
            assert_eq!(body["code"], "auth.forbidden", "{method} {path}");
        }
    });
}

/// One request of a recorded journey (rsconnect-python 1.34.1, R's
/// rsconnect 1.12.0, against a stand-in of Posit Connect): method, path,
/// body, and the status Connect gave. `GUID` is the journey's content,
/// `BUNDLE` the last uploaded bundle, `TASK` the last task; a body `@py`
/// or `@r` is the recorded bundle, sent as that client sends it.
type Step = (&'static str, &'static str, &'static str, u16);

const PY_OLD_SERVER: &[Step] = &[
    ("GET", "/__api__/server_settings", "", 200),
    ("GET", "/__api__/v1/content?name=fastapi", "", 200),
    ("GET", "/__api__/server_settings", "", 200),
    ("POST", "/__api__/v1/content", r#"{"name": "fastapi"}"#, 200),
    (
        "PATCH",
        "/__api__/v1/content/GUID",
        r#"{"title": "fastapi"}"#,
        200,
    ),
    ("POST", "/__api__/v1/content/GUID/bundles", "@py", 200),
    (
        "POST",
        "/__api__/v1/content/GUID/deploy",
        r#"{"bundle_id": "BUNDLE"}"#,
        202,
    ),
    ("GET", "/__api__/v1/tasks/TASK?wait=1", "", 200),
    ("GET", "/content/GUID/", "", 200),
];

/// The same client against a server of 2025.06.0 or later, as recorded:
/// a draft, which this Hub refuses (C15).
const PY_DRAFT: &[Step] = &[
    (
        "POST",
        "/__api__/v1/content",
        r#"{"name": "fastapi-draft"}"#,
        200,
    ),
    ("POST", "/__api__/v1/content/GUID/bundles", "@py", 200),
    (
        "POST",
        "/__api__/v1/content/GUID/deploy",
        r#"{"bundle_id": "BUNDLE", "activate": false}"#,
        400,
    ),
];

/// Posit Publisher 2.12.0's first deployment, as its source makes it
/// (connect-ides.md): a preflight, content with an empty name, an upload
/// with `Content-Type: application/gzip` and `X-Content-Checksum` (`@pub`),
/// the `PATCH` of its settings after the upload, the deployment, and the
/// task polled with `first` alone every 500 ms.
const PUBLISHER_FIRST: &[Step] = &[
    ("GET", "/__api__/v1/user", "", 200),
    ("GET", "/__api__/server_settings", "", 200),
    ("GET", "/__api__/server_settings/applications", "", 200),
    (
        "GET",
        "/__api__/server_settings/scheduler/python-fastapi",
        "",
        200,
    ),
    ("GET", "/__api__/v1/server_settings/python", "", 200),
    ("GET", "/__api__/v1/server_settings/r", "", 200),
    ("GET", "/__api__/v1/server_settings/quarto", "", 200),
    ("GET", "/__api__/v1/server_settings/nodejs", "", 404),
    ("POST", "/__api__/v1/content", r#"{"name": ""}"#, 200),
    ("POST", "/__api__/v1/content/GUID/bundles", "@pub", 200),
    (
        "PATCH",
        "/__api__/v1/content/GUID",
        r#"{"name": "", "title": "Publisher app", "description": ""}"#,
        200,
    ),
    (
        "POST",
        "/__api__/v1/content/GUID/deploy",
        r#"{"bundle_id": "BUNDLE"}"#,
        202,
    ),
    ("GET", "/__api__/v1/tasks/TASK?first=0", "", 200),
    ("GET", "/content/GUID/", "", 200),
];

const R_FIRST: &[Step] = &[
    (
        "GET",
        "/__api__/applications?filter=account_id:N&filter=name:rshiny&count=100&start=0&cont=",
        "",
        200,
    ),
    ("POST", "/__api__/v1/content", r#"{"name": "rshiny"}"#, 200),
    ("POST", "/__api__/v1/content/GUID/bundles", "@r", 200),
    (
        "POST",
        "/__api__/v1/content/GUID/deploy",
        r#"{"bundle_id": "BUNDLE"}"#,
        202,
    ),
    ("GET", "/__api__/v1/tasks/TASK?first=0&wait=1", "", 200),
    // The redeployment with a record.
    ("GET", "/__api__/v1/content/GUID", "", 200),
    ("POST", "/__api__/v1/content/GUID/bundles", "@r", 200),
    (
        "POST",
        "/__api__/v1/content/GUID/deploy",
        r#"{"bundle_id": "BUNDLE"}"#,
        202,
    ),
    ("GET", "/__api__/v1/tasks/TASK?first=0&wait=1", "", 200),
];

#[test]
fn the_recorded_publishing_requests_get_connect_s_statuses() {
    let w = World::start(Uv::StandIn);
    let key = w.key(&w.pat, None);
    let number = w
        .api("GET", "/api/v1/users/me", &w.pat, b"", "application/json")
        .json()["number"]
        .to_string();
    let py = archive("py-fastapi", &[]);
    let r = tar_gz(&fixture_files("r-shiny"));
    for (journey, steps) in [
        ("py-fastapi-oldserver", PY_OLD_SERVER),
        ("py-fastapi-first", PY_DRAFT),
        ("r-shiny-first", R_FIRST),
        ("publisher-first", PUBLISHER_FIRST),
    ] {
        let (mut guid, mut bundle, mut task) = (String::new(), String::new(), String::new());
        for (method, path, body, status) in steps {
            let path = path
                .replace("GUID", &guid)
                .replace("TASK", &task)
                .replace("account_id:N", &format!("account_id:{number}"));
            let body = body.replace("BUNDLE", &bundle);
            let reply = match body.as_str() {
                "@py" => w.upload_chunked(&key, &guid, &py, 256),
                "@r" => w.upload(&key, &guid, &r),
                "@pub" => {
                    let header = format!("Key {key}");
                    let checksum = content_checksum(&py);
                    w.send(
                        "POST",
                        &path,
                        &[
                            ("Authorization", &header),
                            ("Content-Type", "application/gzip"),
                            ("X-Content-Checksum", &checksum),
                            ("User-Agent", "PositPublisher/2.12.0"),
                        ],
                        &py,
                    )
                }
                _ => w.connect(method, &path, &key, &body),
            };
            let what = format!("{journey}: {method} {path}");
            if path.starts_with("/content/") {
                // The content check: the clients pass any status below 500;
                // this deployment failed, so nothing is active.
                assert!(reply.status < 500, "{what}");
                continue;
            }
            assert_eq!(reply.status, *status, "{what}: {}", reply.text());
            let answer = reply.json();
            if path.ends_with("/bundles") {
                bundle = answer["id"].as_str().unwrap().to_owned();
            } else if path.ends_with("/deploy") && *status == 202 {
                task = answer["task_id"].as_str().unwrap().to_owned();
            } else if path.ends_with("/deploy") {
                assert!(
                    answer["error"]
                        .as_str()
                        .unwrap()
                        .starts_with("connect.draft_unsupported:")
                );
            } else if path.starts_with("/__api__/v1/tasks/") {
                // Every field the clients read, with its type; then polled
                // to the end as they do.
                assert!(answer["output"].is_array(), "{answer}");
                assert!(answer["last"].is_u64());
                assert!(answer["finished"].is_boolean());
                assert!(answer["code"].is_i64());
                assert!(answer["error"].is_string());
                // R and Python wait a second at each poll; Publisher asks
                // with `first` alone, every 500 ms.
                let waits = path.contains("wait=");
                let (end, lines) = w.poll_to_end(&key, &task, Duration::from_secs(300), waits);
                assert_eq!(end["finished"], true);
                assert!(!end["error"].as_str().unwrap().is_empty(), "{end}");
                assert!(lines.last().unwrap().starts_with("Its log on the Hub: "));
            } else if *method == "POST" && path == "/__api__/v1/content" {
                guid = answer["guid"].as_str().unwrap().to_owned();
            }
        }
    }
}

#[test]
fn an_r_shiny_bundle_converts_and_plans() {
    if std::env::var("OPENSEAT_SKIP_R_TESTS").as_deref() == Ok("1") {
        eprintln!("SKIPPED: OPENSEAT_SKIP_R_TESTS=1");
        return;
    }
    let (version, r) = find_r().expect("R with Rscript beside it, or OPENSEAT_SKIP_R_TESTS=1");
    // A repository that does not answer: the deployment ends in `restore`.
    let w = World::start_with(Uv::StandIn, &r_config(&version, &r));
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "rshiny");
    let task = w.publish(&key, &guid, &tar_gz(&fixture_files("r-shiny")));
    let (end, lines) = w.follow(&key, &task, Duration::from_secs(600));
    let all = lines.join("\n");
    assert!(all.contains("Connect bundle of mode `shiny`"), "{all}");
    assert!(all.contains("[convert] done"), "{all}");
    assert!(all.contains("[plan] done"), "{all}");
    if std::env::var_os(R_REPOSITORY).is_some() {
        assert_eq!(end["code"], 0, "{end}\n{all}");
        assert!(all.contains("[activate] done"), "{all}");
    } else {
        assert!(all.contains("[restore] failed"), "{all}");
        assert_eq!(end["code"], 1);
        assert!(
            end["error"].as_str().unwrap().starts_with("restore."),
            "{end}"
        );
    }
}

/// Needs uv and the package index; see the top of the file.
#[test]
fn a_fastapi_application_is_published_and_reads_its_viewer() {
    let w = World::start(Uv::Real);
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "showing");
    // Nothing deployed yet: the content check is not found.
    let check = w.connect("GET", &format!("/content/{guid}/"), &key, "");
    not_found(&check, "before the deployment");
    let env = w.connect(
        "PATCH",
        &format!("/__api__/v1/content/{guid}/environment"),
        &key,
        r#"[{"name": "MY_SETTING", "value": "hello"}]"#,
    );
    assert_eq!(env.status, 200, "{}", env.text());
    // The recorded bundle, without `uvicorn` as Connect's bundles are.
    let task = w.publish(
        &key,
        &guid,
        &fastapi_archive(SHOWING_APP, REQUIREMENTS_WITHOUT_SERVER),
    );
    let (end, lines) = w.follow(&key, &task, Duration::from_secs(900));
    let all = lines.join("\n");
    assert_eq!(end["code"], 0, "{end}\n{all}");
    assert_eq!(end["error"], "");
    assert!(
        all.contains("uvicorn added, unpinned, to the packages of requirements.txt"),
        "{all}"
    );
    assert!(all.contains("[activate] done"), "{all}");
    let item = w
        .connect("GET", &format!("/__api__/v1/content/{guid}"), &key, "")
        .json();
    assert_eq!(item["app_mode"], "python-fastapi");
    let url = item["content_url"].as_str().unwrap().to_owned();
    let tail = &lines[lines.len() - 3..];
    assert!(
        tail[0].starts_with("Deployed version 1 of space `showing`"),
        "{all}"
    );
    assert_eq!(
        tail[1].trim_end_matches('/'),
        format!("Its address: {}", url.trim_end_matches('/'))
    );
    assert_eq!(
        tail[2],
        format!("Its page on the Hub: {}/auth/spaces/{guid}", w.origin())
    );
    // The content check answers `200` now, on the Hub host, unforwarded.
    let check = w.connect("GET", &format!("/content/{guid}/"), &key, "");
    assert_eq!(check.status, 200, "{}", check.text());
    assert!(check.header("location").is_none());

    // A signed-in viewer is named to the application as Connect names
    // them (§6); a forged header never arrives; no variable of Connect is
    // set.
    let bearer = format!("Bearer {}", w.pat);
    let shown = http(
        w.port,
        "GET",
        &format!("showing.apps.test:{}", w.port),
        "/",
        &[
            ("Authorization", &bearer),
            ("RStudio-Connect-Credentials", r#"{"user": "mallory"}"#),
        ],
        None,
    );
    assert_eq!(shown.status, 200, "{}", shown.text());
    let shown = shown.json();
    let credentials: Value = serde_json::from_str(shown["credentials"].as_str().unwrap()).unwrap();
    assert_eq!(credentials["user"], "pat");
    assert!(credentials["groups"].is_array());
    // Shiny for R's `session$user` reads the same value.
    assert_eq!(shown["shiny"], shown["credentials"]);
    assert_eq!(shown["connect_env"], json!([]));
    assert_eq!(shown["setting"], "hello");

    // A redeployment reaches the same space, with an unchanged
    // `requirements.txt`, and keeps the identity header on.
    let task = w.publish(
        &key,
        &guid,
        &fastapi_archive(&format!("{SHOWING_APP}# 2\n"), REQUIREMENTS_WITHOUT_SERVER),
    );
    let (end, lines) = w.follow(&key, &task, Duration::from_secs(900));
    assert_eq!(end["code"], 0, "{end}\n{}", lines.join("\n"));
    assert!(lines[0].starts_with("Deploying to space `showing`"));
    let space = w.space(&w.pat, &guid);
    assert_eq!(space["active_version"], 2, "{space}");
    let shown = http(
        w.port,
        "GET",
        &format!("showing.apps.test:{}", w.port),
        "/",
        &[("Authorization", &bearer)],
        None,
    );
    assert!(shown.json()["credentials"].is_string(), "{}", shown.text());
}

/// Needs uv and the package index. The recorded bundle as it is, its
/// `requirements.txt` naming `fastapi` alone: what today's releases do is
/// reported, not judged, since the versions are the index's. On
/// 2026-12-04 they did not start (see [`REQUIREMENTS`]). What is checked
/// is the Hub's part: the conversion and the plan pass, and a start that
/// fails tells the publisher to pin versions.
#[test]
fn the_recorded_bundle_unpinned_is_reported() {
    let w = World::start(Uv::Real);
    let key = w.key(&w.pat, None);
    let guid = w.create(&key, "unpinned");
    let task = w.publish(&key, &guid, &archive("py-fastapi", &[]));
    let (end, lines) = w.follow(&key, &task, Duration::from_secs(900));
    let all = lines.join("\n");
    assert!(all.contains("[plan] done"), "{all}");
    if end["code"] == 0 {
        eprintln!("NOTE: today's releases of the recorded bundle's packages start");
        return;
    }
    let error = end["error"].as_str().unwrap();
    eprintln!("NOTE: today's releases of the recorded bundle's packages did not run: {error}");
    let ended = w.ended(&task);
    if ended["phase"] == "start" {
        assert!(
            error.ends_with(openseat_ext_connect::tasks::PIN_HINT),
            "{error}"
        );
    }
}

/// A directory with a FastAPI application for a client to publish.
fn fastapi_dir(parent: &Path) -> PathBuf {
    let dir = parent.join("fastapi-app");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.py"), SHOWING_APP).unwrap();
    std::fs::write(dir.join("requirements.txt"), REQUIREMENTS).unwrap();
    dir
}

/// Runs a client; its output, after the test's own output.
fn run_client(mut command: Command, home: &Path) -> (bool, String) {
    command
        .env("HOME", home)
        .env("NO_PROXY", "localhost,127.0.0.1")
        .env("no_proxy", "localhost,127.0.0.1");
    let output = command.output().expect("the client runs");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprintln!(
        "--- the client printed:\n{text}--- (exit: {})",
        output.status
    );
    (output.status.success(), text)
}

/// `rsconnect-python` against the Hub: registering, a first deployment of
/// a FastAPI application, and a redeployment. Runs when
/// `OPENSEAT_RSCONNECT` names the `rsconnect` program, with the real uv.
#[test]
fn rsconnect_python_deploys_to_the_hub() {
    let Some(program) = common::client_program("OPENSEAT_RSCONNECT", "rsconnect-python's program")
    else {
        return;
    };
    let w = World::start(Uv::Real);
    let key = w.key(&w.pat, None);
    let home = tempfile::tempdir().unwrap();
    let app = fastapi_dir(home.path());

    let mut add = Command::new(&program);
    add.args([
        "add",
        "--server",
        &w.origin(),
        "--name",
        "hub",
        "--api-key",
        &key,
    ]);
    let (ok, text) = run_client(add, home.path());
    assert!(ok, "{text}");

    for round in 0..2 {
        let mut deploy = Command::new(&program);
        deploy
            .args([
                "deploy",
                "fastapi",
                "-n",
                "hub",
                "--title",
                "client-fastapi",
            ])
            .arg(&app);
        let (ok, text) = run_client(deploy, home.path());
        assert!(ok, "round {round}: {text}");
        assert!(
            text.contains("Deploying to space `client-fastapi`"),
            "{text}"
        );
        assert!(text.contains("[activate] done"), "{text}");
    }
    let list = w.connect("GET", "/__api__/v1/content", &key, "").json();
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list[0]["app_mode"], "python-fastapi");
}

/// R's `rsconnect` against the Hub: `addServer()`, `connectApiUser()` and
/// `deployApp()` of a Shiny application. Runs when `OPENSEAT_RSCRIPT`
/// names `Rscript` and its library (`R_LIBS`) holds `rsconnect` and
/// `shiny`. The Hub restores from `OPENSEAT_TEST_R_REPOSITORY` and must
/// succeed; without it, from an address where nothing answers, and what is
/// checked is that the client gets as far as `restore` and shows the Hub's
/// lines and error.
#[test]
fn r_rsconnect_deploys_to_the_hub() {
    let Some(rscript) = common::client_program("OPENSEAT_RSCRIPT", "Rscript") else {
        return;
    };
    let (version, r) = find_r().expect("R for the Hub");
    let w = World::start_with(Uv::StandIn, &r_config(&version, &r));
    let key = w.key(&w.pat, None);
    let home = tempfile::tempdir().unwrap();
    let app = home.path().join("rshiny");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("app.R"),
        "library(shiny)\nshinyApp(fluidPage(\"hello\"), function(input, output) {})\n",
    )
    .unwrap();
    let script = format!(
        "library(rsconnect)\n\
         addServer(\"{origin}\", name = \"hub\")\n\
         connectApiUser(server = \"hub\", apiKey = \"{key}\")\n\
         ok <- tryCatch(deployApp(\"{app}\", server = \"hub\", account = \"pat\", \
           launch.browser = FALSE, forceUpdate = TRUE, logLevel = \"normal\"), \
           error = function(e) {{ print(e); FALSE }})\n\
         cat(\"deployApp:\", isTRUE(ok), \"\\n\")\n",
        origin = w.origin(),
        app = app.display(),
    );
    let mut command = Command::new(&rscript);
    command.args(["-e", &script]);
    let (_, text) = run_client(command, home.path());
    assert!(text.contains("Deploying to space `rshiny`"), "{text}");
    assert!(text.contains("[convert] done"), "{text}");
    if std::env::var_os(R_REPOSITORY).is_some() {
        assert!(text.contains("[activate] done"), "{text}");
        assert!(text.contains("deployApp: TRUE"), "{text}");
    } else {
        assert!(text.contains("restore."), "{text}");
        assert!(text.contains("deployApp: FALSE"), "{text}");
    }
}
