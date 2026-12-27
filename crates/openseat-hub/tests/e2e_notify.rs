//! Notifications for real (webhooks G-3, G-4): the Hub inside this process
//! behind its real listener, with the `process` backend, a clock the test
//! moves, the real `openseat` CLI, and a stand-in receiver that speaks TLS
//! on loopback, records every call and answers as the test says. The rules
//! of the outbox (lanes, caps, waits) are tested with fakes in
//! `openseat-deploy/tests/notify.rs`.
//!
//! The scripts need bash.

mod common;

use common::{Reply, cli_command, http};
use hmac::{Hmac, Mac};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::repo::{EventRepo, NotifyRepo, SpaceRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use sha2::Sha256;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PASSWORD: &str = "a password of the test";
const SPACE: &str = "nightly-load";
const MINUTE: i64 = 60_000;

fn real_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// The host's clock moved by what the test sets.
struct MovedClock {
    origin: Instant,
    offset: AtomicI64,
}

impl MovedClock {
    fn forward(&self, by: i64) {
        self.offset.fetch_add(by, Ordering::SeqCst);
    }
}

impl openseat_dispatch::Clock for MovedClock {
    fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap()
    }

    fn wall_ms(&self) -> i64 {
        real_ms() + self.offset.load(Ordering::SeqCst)
    }

    fn sleep(&self, duration: Duration) -> openseat_dispatch::clock::Sleep {
        // The sender looks every five seconds; a test does not wait that
        // long for each look.
        Box::pin(tokio::time::sleep(duration.min(Duration::from_millis(300))))
    }
}

/// One call the receiver got.
#[derive(Clone, Debug)]
struct Call {
    head: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// How the receiver answers a call.
#[derive(Clone, Debug)]
enum Answer {
    Status(u16),
    /// A status with one more header line.
    With(u16, String),
}

struct Receiver {
    port: u16,
    ca_pem: String,
    calls: Arc<Mutex<Vec<Call>>>,
    script: Arc<Mutex<VecDeque<Answer>>>,
    default: Arc<Mutex<Answer>>,
}

impl Receiver {
    async fn start() -> Receiver {
        let _ = rustls::crypto::ring::default_provider().install_default();
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "receiver CA");
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .signed_by(&leaf_key, &ca, &ca_key)
            .unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::new()));
        let default = Arc::new(Mutex::new(Answer::Status(200)));
        let (c, s, d) = (calls.clone(), script.clone(), default.clone());
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    return;
                };
                let (acceptor, calls, script, default) =
                    (acceptor.clone(), c.clone(), s.clone(), d.clone());
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buffer = Vec::new();
                    let (head_end, headers) = loop {
                        let mut chunk = [0u8; 4096];
                        let Ok(n) = tls.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                        let mut slots = [httparse::EMPTY_HEADER; 32];
                        let mut request = httparse::Request::new(&mut slots);
                        if let Ok(httparse::Status::Complete(end)) = request.parse(&buffer) {
                            let headers: Vec<(String, String)> = request
                                .headers
                                .iter()
                                .map(|h| {
                                    (
                                        h.name.to_owned(),
                                        String::from_utf8_lossy(h.value).into_owned(),
                                    )
                                })
                                .collect();
                            let head = format!(
                                "{} {}",
                                request.method.unwrap_or(""),
                                request.path.unwrap_or("")
                            );
                            break (end, (head, headers));
                        }
                    };
                    let length = headers
                        .1
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    while buffer.len() < head_end + length {
                        let mut chunk = [0u8; 4096];
                        let Ok(n) = tls.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    calls.lock().unwrap().push(Call {
                        head: headers.0,
                        headers: headers.1,
                        body: buffer[head_end..].to_vec(),
                    });
                    let answer = script
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| default.lock().unwrap().clone());
                    let (status, extra) = match answer {
                        Answer::Status(status) => (status, String::new()),
                        Answer::With(status, line) => (status, format!("{line}\r\n")),
                    };
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = tls.write_all(reply.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        Receiver {
            port,
            ca_pem: ca.pem(),
            calls,
            script,
            default,
        }
    }

    fn url(&self) -> String {
        format!("https://localhost:{}/hooks/abc", self.port)
    }

    fn answer(&self, answers: &[Answer]) {
        self.script.lock().unwrap().extend(answers.iter().cloned());
    }

    fn answer_all(&self, status: u16) {
        *self.default.lock().unwrap() = Answer::Status(status);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// Waits until the receiver has `count` calls.
    fn calls_until(&self, count: usize) -> Vec<Call> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.calls().len() < count {
            assert!(
                Instant::now() < deadline,
                "{} calls, not {count}",
                self.calls().len()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        self.calls()
    }
}

struct World {
    runtime: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    _stop: tokio::sync::watch::Sender<bool>,
    token: String,
    receiver: Receiver,
}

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

impl World {
    /// `notifications` is the text of the `[notifications]` table, none for
    /// a Hub that has it off; `more` is any other configuration.
    fn start(notifications: Option<&str>, more: &str) -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osn")
            .tempdir_in("/tmp")
            .unwrap();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let receiver = runtime.block_on(Receiver::start());
        let ca = dir.path().join("receiver-ca.pem");
        std::fs::write(&ca, &receiver.ca_pem).unwrap();
        let table = notifications.map_or(String::new(), |t| {
            format!("[notifications]\nenabled = true\n{t}\n")
        });
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
             [safeguards]\nallow_unprotected = true\n\n\
             {more}\n{table}",
            dir.path().display()
        );
        let text = format!(
            "{text}\n{}",
            openseat_store::testing_postgres::database_table_for(dir.path())
        );
        let text = if text.contains("[integrations]") {
            text.replace(
                "[integrations]\n",
                &format!("[integrations]\nca_file = \"{}\"\n", ca.display()),
            )
        } else {
            format!("{text}\n[integrations]\nca_file = \"{}\"\n", ca.display())
        };
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let clock = Arc::new(MovedClock {
            origin: Instant::now(),
            offset: AtomicI64::new(0),
        });
        let (app, token) = runtime.block_on(async {
            let app = startup::build_with_clocks(
                config,
                None,
                Arc::new(openseat_auth::SystemClock),
                openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                clock.clone(),
            )
            .await
            .unwrap();
            startup::recover(&app).await.unwrap();
            let otp = app
                .auth
                .init_admin("admin", Some("admin@example.com"))
                .await
                .unwrap()
                .password;
            let token = token_for(&app, "admin", &otp, true).await;
            (app, token)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        for _ in 0..200 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        World {
            runtime,
            dir,
            port,
            app,
            clock,
            _stop: stop,
            token,
            receiver,
        }
    }

    fn api_as(&self, token: &str, method: &str, path: &str, json: Option<&str>) -> Reply {
        self.api_with(token, method, path, json, &[])
    }

    fn api_with(
        &self,
        token: &str,
        method: &str,
        path: &str,
        json: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Reply {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![("Authorization", bearer.as_str())];
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        headers.extend_from_slice(extra);
        http(
            self.port,
            method,
            "localhost",
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    fn api(&self, method: &str, path: &str, json: Option<&str>) -> Reply {
        self.api_as(&self.token, method, path, json)
    }

    fn cli(&self, dir: &Path, args: &[&str]) -> common::Ran {
        let config = self.dir.path().join("cli");
        std::fs::create_dir_all(&config).unwrap();
        let mut command = cli_command(&config, args);
        command
            .current_dir(dir)
            .env("OPENSEAT_SERVER", format!("http://localhost:{}", self.port))
            .env("OPENSEAT_TOKEN", &self.token);
        common::run(command, None)
    }

    fn user(&self, name: &str, role: &str) -> String {
        let body = serde_json::json!({ "name": name, "role": role });
        let reply = self.api("POST", "/api/v1/users", Some(&body.to_string()));
        assert_eq!(reply.status, 201, "{}", reply.text());
        let otp = reply.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        self.runtime
            .block_on(token_for(&self.app, name, &otp, false))
    }

    /// A bash script that fails or passes as `mode` says.
    fn project(&self) -> PathBuf {
        let dir = self.dir.path().join(SPACE);
        std::fs::create_dir_all(&dir).unwrap();
        let mode = self.dir.path().join("mode");
        std::fs::write(&mode, "ok").unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!(
                "schema_version = 1\n\n[space]\nname = \"{SPACE}\"\ntype = \"script-bash\"\n\
                 title = \"TITLE-MARKER-70\"\n\n[access]\nvisibility = \"all_users\"\n\n[job]\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("main.sh"),
            format!(
                "#!/bin/bash\necho LOG-MARKER-71\ncase $(cat {}) in\n  fail) exit 3;;\nesac\n",
                mode.display()
            ),
        )
        .unwrap();
        dir
    }

    /// Starts a run and waits for its end.
    fn run_to_end(&self, mode: &str) -> serde_json::Value {
        std::fs::write(self.dir.path().join("mode"), mode).unwrap();
        let reply = self.api("POST", &format!("/api/v1/spaces/{SPACE}/runs"), Some("{}"));
        assert_eq!(reply.status, 202, "{}", reply.text());
        let id = reply.json()["id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let run = self.api("GET", &format!("/api/v1/runs/{id}"), None).json();
            if !["queued", "running"].contains(&run["state"].as_str().unwrap()) {
                return run;
            }
            assert!(Instant::now() < deadline, "the run did not end: {run}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `PUT .../notify` with the revision just read.
    fn put(&self, token: &str, body: &str) -> Reply {
        let path = format!("/api/v1/spaces/{SPACE}/notify");
        let read = self.api_as(token, "GET", &path, None);
        let revision = if read.status == 200 {
            read.json()["revision"].to_string()
        } else {
            "0".to_owned()
        };
        self.api_with(
            token,
            "PUT",
            &path,
            Some(body),
            &[("If-Match", revision.as_str())],
        )
    }

    fn set(&self, on: &str) -> serde_json::Value {
        let body = serde_json::json!({"url": self.receiver.url(), "on": on});
        let reply = self.put(&self.token, &body.to_string());
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    fn events(&self, kind: &str) -> Vec<serde_json::Value> {
        self.runtime.block_on(async {
            let space = self.app.store.space_by_name(SPACE).await.unwrap().unwrap();
            self.app
                .store
                .list_events(Some(space.id), None, 1000)
                .await
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == kind)
                .map(|e| serde_json::to_value(&e).unwrap())
                .collect()
        })
    }

    fn events_until(&self, kind: &str, count: usize) -> Vec<serde_json::Value> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let found = self.events(kind);
            if found.len() >= count {
                return found;
            }
            assert!(Instant::now() < deadline, "no {count} {kind} events");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn rows(&self) -> usize {
        self.runtime.block_on(async {
            let space = self.app.store.space_by_name(SPACE).await.unwrap().unwrap();
            self.app.store.notify_rows(space.id).await.unwrap().len()
        })
    }

    fn rows_until(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.rows() != count {
            assert!(
                Instant::now() < deadline,
                "{} rows, not {count}",
                self.rows()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Moves the clock to just after the start of the next hour.
    fn next_hour(&self) {
        let hour = 60 * MINUTE;
        let now = openseat_dispatch::Clock::wall_ms(self.clock.as_ref());
        self.clock.forward((now / hour + 1) * hour + 1_000 - now);
    }

    fn forward(&self, minutes: i64) {
        self.clock.forward(minutes * MINUTE);
    }
}

fn code(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code in {}", reply.text()))
        .to_owned()
}

/// The signature the receiver can check: `t=<seconds>,v1=<hex>`.
fn verifies(call: &Call, secret: &str) -> bool {
    let header = call.header("X-OpenSeat-Signature").unwrap();
    let (time, tag) = header.split_once(",v1=").unwrap();
    let seconds = time.strip_prefix("t=").unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(seconds.as_bytes());
    mac.update(b".");
    mac.update(&call.body);
    let expected: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    expected == tag
}

const ALLOW_LOCALHOST: &str = "allow_private_hosts = [\"localhost\"]\n";

#[test]
fn g3_a_failed_run_delivers_one_signed_notification_and_settings_hold_their_rules() {
    // Off: setting is refused and no row is written.
    let off = World::start(None, "");
    let dir = off.project();
    off.cli(&dir, &["deploy"]).ok();
    let reply = off.put(&off.token, r#"{"url": "https://alerts.example.com/h"}"#);
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code(&reply), "notify.disabled");
    off.run_to_end("fail");
    assert_eq!(off.rows(), 0);
    assert!(off.receiver.calls().is_empty());
    drop(off);

    let w = World::start(Some(ALLOW_LOCALHOST), "");
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    let path = format!("/api/v1/spaces/{SPACE}/notify");
    assert_eq!(w.api("GET", &path, None).status, 404);
    assert_eq!(code(&w.api("GET", &path, None)), "notify.not_set");

    // A collaborator may read but not set.
    let carl = w.user("carl", "publisher");
    w.runtime.block_on(async {
        use openseat_store::model::{AccessRule, Principal, SpaceRole};
        use openseat_store::repo::AccessRepo;
        let space = w.app.store.space_by_name(SPACE).await.unwrap().unwrap();
        let carl = w.app.store.user_by_name("carl").await.unwrap().unwrap();
        w.app
            .store
            .put_access_rule(&AccessRule {
                created_at: real_ms(),
                space_id: space.id,
                principal: Principal::User(carl.id),
                role: SpaceRole::Collaborator,
                galaxy_bound: false,
            })
            .await
            .unwrap();
    });
    let body = serde_json::json!({"url": w.receiver.url()}).to_string();
    let reply = w.put(&carl, &body);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code(&reply), "auth.forbidden");
    // A change without `If-Match` is refused.
    let reply = w.api("PUT", &path, Some(&body));
    assert_eq!(reply.status, 400, "{}", reply.text());

    // The owner sets it: the secret is in this answer only.
    let set = w.set("failure");
    let secret = set["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("oshn_"), "{set}");
    assert_eq!(set["host"], "localhost");
    let shown = w.api("GET", &path, None);
    assert_eq!(shown.status, 200);
    assert!(shown.json().get("secret").is_none());
    assert!(!shown.text().contains("hooks/abc"), "{}", shown.text());
    let seen_by_carl = w.api_as(&carl, "GET", &path, None);
    assert_eq!(seen_by_carl.status, 200, "{}", seen_by_carl.text());
    // The store holds the address and the secret sealed.
    w.runtime.block_on(async {
        let space = w.app.store.space_by_name(SPACE).await.unwrap().unwrap();
        let row = w.app.store.notify(space.id).await.unwrap().unwrap();
        let plain = [w.receiver.url().into_bytes(), secret.clone().into_bytes()];
        for sealed in [&row.url_ciphertext, &row.secret_ciphertext] {
            for plain in &plain {
                assert!(!sealed.windows(plain.len()).any(|w| w == plain.as_slice()));
            }
        }
    });

    // A run that passes delivers nothing with `on = failure`; one that
    // fails delivers `run.ended`, signed.
    w.run_to_end("ok");
    let failed = w.run_to_end("fail");
    let calls = w.receiver.calls_until(1);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(w.receiver.calls().len(), 1);
    let call = &calls[0];
    assert_eq!(call.head, "POST /hooks/abc");
    assert_eq!(call.header("Content-Type"), Some("application/json"));
    assert!(
        call.header("User-Agent")
            .unwrap()
            .starts_with("OpenSeat-Hub/")
    );
    assert_eq!(call.header("X-OpenSeat-Event"), Some("run.ended"));
    assert!(verifies(call, &secret));
    assert!(!verifies(call, "oshn_another"));
    let body = call.json();
    assert_eq!(body["event"], "run.ended");
    assert_eq!(
        body["delivery"],
        call.header("X-OpenSeat-Delivery").unwrap()
    );
    assert_eq!(body["run"]["id"], failed["id"]);
    assert_eq!(body["run"]["state"], "failed");
    assert_eq!(body["space"]["name"], SPACE);
    // Codes, ids and times only: no title, log, output or message.
    let text = String::from_utf8_lossy(&call.body).into_owned();
    for marker in ["MARKER", "TITLE", "main.sh", "exit"] {
        assert!(!text.contains(marker), "{marker} in {text}");
    }
    // Delivered: the row is gone, and the count of rows given up is 0.
    w.rows_until(0);
    assert_eq!(w.api("GET", &path, None).json()["given_up"], 0);

    // `on = always`: a success is delivered, and the next deployment.
    w.set("always");
    w.run_to_end("ok");
    let calls = w.receiver.calls_until(2);
    assert_eq!(calls[1].json()["run"]["state"], "succeeded");
    w.cli(&dir, &["deploy"]).ok();
    let calls = w.receiver.calls_until(3);
    assert_eq!(
        calls[2].header("X-OpenSeat-Event"),
        Some("deployment.ended")
    );
    assert_eq!(calls[2].json()["deployment"]["state"], "succeeded");

    // The events name no address and no secret.
    {
        let events = w.events_until("notify.set", 1);
        let text = serde_json::to_string(&events).unwrap();
        assert!(
            !text.contains("hooks/abc") && !text.contains(&secret),
            "{text}"
        );
    }

    // The CLI: show, test, rotate, clear.
    let ran = w.cli(&dir, &["notify", "-s", SPACE]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert!(ran.stdout.contains("localhost"), "{}", ran.all());
    assert!(!ran.stdout.contains(&secret));
    let ran = w.cli(&dir, &["notify", "-s", SPACE, "--test"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let calls = w.receiver.calls_until(4);
    assert_eq!(calls[3].header("X-OpenSeat-Event"), Some("test"));
    let ran = w.cli(&dir, &["notify", "-s", SPACE, "--rotate-secret"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let rotated = ran
        .stdout
        .split_whitespace()
        .find(|w| w.starts_with("oshn_"))
        .unwrap_or_else(|| panic!("no secret in {}", ran.all()))
        .to_owned();
    assert_ne!(rotated, secret);
    w.run_to_end("ok");
    let calls = w.receiver.calls_until(5);
    assert!(verifies(&calls[4], &rotated));
    assert!(!verifies(&calls[4], &secret));
    assert_eq!(w.events_until("notify.secret_rotated", 1).len(), 1);

    // Clearing deletes what waits.
    w.receiver.answer_all(503);
    w.run_to_end("ok");
    w.receiver.calls_until(6);
    w.rows_until(1);
    let ran = w.cli(&dir, &["notify", "-s", SPACE, "--clear"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert_eq!(w.rows(), 0);
    assert_eq!(w.api("GET", &path, None).status, 404);
    assert_eq!(w.events_until("notify.cleared", 1).len(), 1);
}

#[test]
fn g3_a_receiver_that_fails_is_tried_again_and_a_wrong_address_is_given_up() {
    let w = World::start(Some(ALLOW_LOCALHOST), "");
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    w.set("failure");
    let path = format!("/api/v1/spaces/{SPACE}/notify");

    // `503`, then `200`: delivered on the second try, one minute later,
    // with the same delivery id and a new signature.
    w.receiver.answer(&[Answer::Status(503)]);
    w.run_to_end("fail");
    w.receiver.calls_until(1);
    w.rows_until(1);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(w.receiver.calls().len(), 1);
    w.forward(2);
    let calls = w.receiver.calls_until(2);
    w.rows_until(0);
    assert_eq!(
        calls[0].header("X-OpenSeat-Delivery"),
        calls[1].header("X-OpenSeat-Delivery")
    );
    assert_eq!(calls[1].json()["delivery"], calls[0].json()["delivery"]);

    // `429` with `Retry-After: 120`: not before two minutes.
    w.receiver
        .answer(&[Answer::With(429, "Retry-After: 120".to_owned())]);
    w.run_to_end("fail");
    w.receiver.calls_until(3);
    w.forward(1);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(w.receiver.calls().len(), 3);
    w.forward(2);
    w.receiver.calls_until(4);
    w.rows_until(0);

    // `404`, `400` and a `302` to a loopback listener: each is given up at
    // once, the redirect is not followed, and `notify.failed` is told once
    // in the hour with the cause and no address.
    let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let trap_port = trap.local_addr().unwrap().port();
    // The first minute of an hour, so that the three fall in one hour.
    w.next_hour();
    for (answer, cause) in [
        (Answer::Status(404), "404"),
        (
            Answer::With(302, format!("Location: http://127.0.0.1:{trap_port}/x")),
            "redirect",
        ),
        (Answer::Status(400), "400"),
    ] {
        let before = w.receiver.calls().len();
        w.receiver.answer(&[answer]);
        w.run_to_end("fail");
        w.receiver.calls_until(before + 1);
        w.rows_until(0);
        let _ = cause;
        // The wait of the space grows with each failure: 1 minute, then 5.
        w.forward(if cause == "404" { 2 } else { 6 });
    }
    assert!(trap.accept().is_err(), "the redirect was followed");
    let told = w.events_until("notify.failed", 1);
    assert_eq!(told.len(), 1, "{told:?}");
    let text = told[0].to_string();
    assert!(text.contains("404"), "{text}");
    assert!(
        !text.contains("hooks/abc") && !text.contains("localhost"),
        "{text}"
    );
    let shown = w.api("GET", &path, None).json();
    assert_eq!(shown["given_up"], 3, "{shown}");
    assert_eq!(shown["last_outcome"], "400");
    assert!(shown["last_outcome_at"].is_string());
}

#[test]
fn g3_a_row_that_waits_a_day_is_given_up() {
    let w = World::start(Some(ALLOW_LOCALHOST), "");
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    w.set("failure");
    w.receiver.answer_all(503);
    w.run_to_end("fail");
    w.receiver.calls_until(1);
    w.rows_until(1);
    w.forward(24 * 60 + 5);
    w.rows_until(0);
    let shown = w
        .api("GET", &format!("/api/v1/spaces/{SPACE}/notify"), None)
        .json();
    assert_eq!(shown["given_up"], 1, "{shown}");
    assert_eq!(shown["last_outcome"], "expired");
    assert_eq!(w.events_until("notify.failed", 1).len(), 1);
}

#[test]
fn g4_an_address_is_refused_unless_the_rule_and_the_lists_allow_it() {
    // No private host is listed: loopback names and literals are refused,
    // and the refusal names the key of notifications.
    let w = World::start(
        Some(""),
        "[integrations]\nallow_private_hosts = [\"localhost\"]\n",
    );
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    for (url, expected) in [
        ("http://alerts.example.com/h", "notify.address_invalid"),
        (
            "https://user:pw@alerts.example.com/h",
            "notify.address_invalid",
        ),
        ("not an address", "notify.address_invalid"),
        (
            &format!("https://alerts.example.com/{}", "a".repeat(2000)),
            "notify.address_invalid",
        ),
        ("https://127.0.0.1/h", "notify.address_refused"),
        ("https://10.1.2.3/h", "notify.address_refused"),
        ("https://[::1]/h", "notify.address_refused"),
        ("https://[::ffff:127.0.0.1]/h", "notify.address_refused"),
        ("https://[::ffff:10.0.0.1]/h", "notify.address_refused"),
        ("https://[64:ff9b::7f00:1]/h", "notify.address_refused"),
        // Listed for the integrations only: not for notifications.
        (&w.receiver.url(), "notify.address_refused"),
    ] {
        let body = serde_json::json!({"url": url}).to_string();
        let reply = w.put(&w.token, &body);
        assert_eq!(reply.status, 400, "{url}: {}", reply.text());
        let reply_code = code(&reply);
        assert!(
            reply_code == expected
                || (expected == "notify.address_refused" && reply_code == "notify.address_invalid"),
            "{url}: {} {}",
            reply_code,
            reply.text()
        );
        if url == w.receiver.url() {
            let message = reply.json()["message"].as_str().unwrap().to_owned();
            assert!(
                message.contains("notifications.allow_private_hosts"),
                "{message}"
            );
            assert!(
                !message.contains("integrations.allow_private_hosts"),
                "{message}"
            );
        }
    }
    // Nothing was set.
    let path = format!("/api/v1/spaces/{SPACE}/notify");
    assert_eq!(w.api("GET", &path, None).status, 404);
    drop(w);

    // With `allow_hosts`, another public host is refused, naming the key.
    let w = World::start(
        Some("allow_hosts = [\"alerts.example.com\"]\nallow_private_hosts = [\"localhost\"]\n"),
        "",
    );
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    let reply = w.put(&w.token, r#"{"url": "https://other.example.org/h"}"#);
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(code(&reply), "notify.host_not_allowed");
    assert!(reply.text().contains("notifications.allow_hosts"));
    // The listed host is accepted (it need not resolve: the rule is
    // applied again at every call).
    let reply = w.put(&w.token, r#"{"url": "https://alerts.example.com/h"}"#);
    assert_eq!(reply.status, 200, "{}", reply.text());
    drop(w);

    // Empty `allow_hosts`: any public host.
    let w = World::start(Some(ALLOW_LOCALHOST), "");
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    let reply = w.put(&w.token, r#"{"url": "https://anything.example.org/h"}"#);
    assert_eq!(reply.status, 200, "{}", reply.text());
}

#[test]
fn g3_a_change_of_owner_suspends_the_notification_until_the_new_owner_sets_it() {
    let w = World::start(Some(ALLOW_LOCALHOST), "");
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    let first = w.set("failure");
    let old_secret = first["secret"].as_str().unwrap().to_owned();
    w.receiver.answer_all(503);
    w.run_to_end("fail");
    w.receiver.calls_until(1);
    w.rows_until(1);
    // The space gets another owner: it moves into a galaxy, and out again to
    // the account that takes the galaxy's offer.
    let dana = w.user("dana", "publisher");
    w.runtime.block_on(async {
        use openseat_store::conformance::{galaxy, galaxy_member};
        use openseat_store::model::{MoveTo, OFFER_LASTS_MS, Principal, SpaceOffer};
        use openseat_store::repo::GalaxyRepo;
        let store = &w.app.store;
        let space = store.space_by_name(SPACE).await.unwrap().unwrap();
        let from = space.owner.user().unwrap();
        let to = store.user_by_name("dana").await.unwrap().unwrap().id;
        let analytics = galaxy("analytics");
        let first = galaxy_member(&analytics, Principal::User(from), "owner");
        store.insert_galaxy(&analytics, &first, 10).await.unwrap();
        let into = MoveTo::Galaxy(analytics.id);
        let moved = w
            .app
            .deployer
            .move_space(space.id, space.revision, into, from, None)
            .await
            .unwrap();
        let now = real_ms();
        let offer = SpaceOffer {
            space_id: space.id,
            created_at: now,
            updated_at: now,
            revision: 1,
            to_user: to,
            by_user: from,
            expires_at: now + OFFER_LASTS_MS,
        };
        store.put_offer(&offer).await.unwrap();
        let moved = w
            .app
            .deployer
            .move_space(space.id, moved.revision, MoveTo::Offered(to), to, None)
            .await
            .unwrap();
        w.app.space_changed(&moved);
    });
    // The rows are gone, GET shows why, the event is recorded.
    assert_eq!(w.rows(), 0);
    let path = format!("/api/v1/spaces/{SPACE}/notify");
    let shown = w.api("GET", &path, None).json();
    assert_eq!(shown["suspended"], "owner_changed", "{shown}");
    assert_eq!(w.events_until("notify.suspended", 2).len(), 2);
    // The next end writes no row, and nothing more is sent.
    let calls = w.receiver.calls().len();
    w.run_to_end("fail");
    assert_eq!(w.rows(), 0);
    w.forward(10);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(w.receiver.calls().len(), calls);
    // The old owner cannot lift it; the new owner's `PUT` makes a new
    // secret and lifts it.
    w.receiver.answer_all(200);
    let body = serde_json::json!({"url": w.receiver.url()}).to_string();
    let reply = w.put(&dana, &body);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let new_secret = reply.json()["secret"].as_str().unwrap().to_owned();
    assert_ne!(new_secret, old_secret);
    assert!(reply.json().get("suspended").is_none_or(|s| s.is_null()));
    w.run_to_end("fail");
    let calls = w.receiver.calls_until(calls + 1);
    assert!(verifies(calls.last().unwrap(), &new_secret));
}

#[test]
fn g3_a_put_of_the_same_address_keeps_the_secret_and_another_address_makes_a_new_one() {
    let w = World::start(Some(ALLOW_LOCALHOST), "");
    let dir = w.project();
    w.cli(&dir, &["deploy"]).ok();
    let first = w.set("failure");
    assert!(first["secret"].is_string());
    // The same address, `on` changed: no secret in the answer.
    let second = w.set("always");
    assert!(second.get("secret").is_none(), "{second}");
    assert_eq!(second["on"], "always");
    // A stale revision is refused.
    let path = format!("/api/v1/spaces/{SPACE}/notify");
    let body = serde_json::json!({"url": w.receiver.url()}).to_string();
    let reply = w.api_with(&w.token, "PUT", &path, Some(&body), &[("If-Match", "1")]);
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code(&reply), "conflict.revision");
    // Another address: a new secret, and what waits goes there.
    w.receiver.answer_all(503);
    w.run_to_end("ok");
    w.receiver.calls_until(1);
    w.rows_until(1);
    w.receiver.answer_all(200);
    let other = format!("https://localhost:{}/elsewhere", w.receiver.port);
    let reply = w.put(&w.token, &serde_json::json!({"url": other}).to_string());
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.json()["secret"].is_string());
    let calls = w.receiver.calls_until(2);
    assert_eq!(calls[1].head, "POST /elsewhere");
    w.rows_until(0);
}
