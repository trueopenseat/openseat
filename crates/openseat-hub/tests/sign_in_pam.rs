//! Sign-in with host accounts (stage 3c, piece 3c.2-B), against a
//! stand-in for `openseat-pam` on a Unix socket inside this process.
//!
//! The Hub is the real one behind its real listener. The stand-in speaks
//! the program's protocol and accepts one password; the real program,
//! which needs root and host accounts, is driven by `e2e_pam` on a host.

mod common;

use common::{Jar, Reply, http};
use openseat_auth::Clock;
use openseat_exec::Protection;
use openseat_exec::fake::FakeBackend;
use openseat_exec::set::KindBackend;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::repo::{EventRepo, GroupRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::pam_protocol::{
    self, Account, Answer, Group, ProtocolError, Request, decode_request, encode_answer,
};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";
/// The one host password the stand-in accepts.
const HOST_PASSWORD: &str = "the host password 7";

#[derive(Default)]
struct MovedClock(AtomicI64);

impl Clock for MovedClock {
    fn now(&self) -> i64 {
        let real = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        real + self.0.load(Ordering::Relaxed)
    }
}

/// The stand-in for `openseat-pam`: one thread per connection, as the
/// program has one process per connection.
struct FakePam {
    socket: PathBuf,
    asked: Arc<AtomicUsize>,
    accounts: Arc<Mutex<HashMap<String, Account>>>,
}

fn account(uid: u32, name: &str, groups: &[&str]) -> Account {
    Account {
        uid,
        gid: uid,
        name: name.to_owned(),
        groups: groups
            .iter()
            .zip(3000u32..)
            .map(|(g, gid)| Group {
                gid,
                name: (*g).to_owned(),
            })
            .collect(),
    }
}

impl FakePam {
    fn start(dir: &Path) -> FakePam {
        let socket = dir.join("pam.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let fake = FakePam {
            socket,
            asked: Arc::default(),
            accounts: Arc::default(),
        };
        let (asked, accounts) = (Arc::clone(&fake.asked), Arc::clone(&fake.accounts));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (asked, accounts) = (Arc::clone(&asked), Arc::clone(&accounts));
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 1024];
                    let answer = loop {
                        let read = match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(read) => read,
                        };
                        bytes.extend_from_slice(&chunk[..read]);
                        match decode_request(&bytes) {
                            Ok(Request::Version) => {
                                break Answer::Versions {
                                    oldest: pam_protocol::VERSION,
                                    newest: pam_protocol::VERSION,
                                };
                            }
                            Ok(Request::Authenticate { user, password, .. }) => {
                                asked.fetch_add(1, Ordering::SeqCst);
                                let found = accounts.lock().unwrap().get(user).cloned();
                                break match found {
                                    Some(a) if password == HOST_PASSWORD.as_bytes() => {
                                        Answer::Accepted(a)
                                    }
                                    _ => Answer::Refused,
                                };
                            }
                            Err(ProtocolError::Incomplete) => {}
                            Err(_) => return,
                        }
                    };
                    let _ = stream.write_all(&encode_answer(&answer).unwrap());
                });
            }
        });
        // An unmapped group besides the mapped one. A name with a control
        // character cannot be sent: the protocol refuses it.
        fake.add(account(1000, "alice", &["developers", "staff"]));
        fake
    }

    fn add(&self, account: Account) {
        self.accounts
            .lock()
            .unwrap()
            .insert(account.name.clone(), account);
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

struct World {
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    fake: FakePam,
    exporter: opentelemetry_sdk::metrics::InMemoryMetricExporter,
    meters: opentelemetry_sdk::metrics::SdkMeterProvider,
    _stop: tokio::sync::watch::Sender<bool>,
}

impl World {
    /// A Hub with the provider `host` of type `pam`, or with none, on a
    /// backend of the `test` kind (see `startup::build_with_backends`).
    fn start(with_pam: bool) -> World {
        Self::start_as(with_pam, "", "")
    }

    /// `keys` are further keys of the provider's entry, and `extra` ends the
    /// configuration.
    fn start_as(with_pam: bool, keys: &str, extra: &str) -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osp")
            .tempdir_in("/tmp")
            .unwrap();
        let fake = FakePam::start(dir.path());
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let provider = if with_pam {
            format!(
                "[[auth.providers]]\nid = \"host\"\nname = \"This server\"\ntype = \"pam\"\n\
                 socket = \"{}\"\ncreate_accounts = [\"developers\"]\n{keys}\
                 [auth.providers.group_map]\ndevelopers = \"devs\"\n",
                fake.socket.display()
            )
        } else {
            String::new()
        };
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             trusted_proxies = [\"127.0.0.1\"]\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"fake\"\nkind = \"test\"\ndefault = true\n\
             [auth]\n{provider}{extra}",
            dir.path().display()
        );
        // A Hub on the testing backend (`process`) refuses any `pam`
        // provider (C49). These tests deploy nothing; their backend is a
        // fake of the `test` kind that declares every protection, as a
        // backend that may hold host accounts' sign-ins does.
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let meters = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
            .with_reader(
                opentelemetry_sdk::metrics::PeriodicReader::builder(exporter.clone()).build(),
            )
            .build();
        let metrics = openseat_telemetry::Metrics::new(
            &opentelemetry::metrics::MeterProvider::meter(&meters, "test"),
            Arc::new(openseat_telemetry::DropCounts::default()),
        );
        listener::install_crypto_provider();
        let clock = Arc::new(MovedClock::default());
        let app = runtime.block_on(async {
            let fake: Arc<dyn KindBackend> = Arc::new(FakeBackend::new());
            let declared = fake.capabilities();
            assert_eq!(declared.protections.len(), Protection::ALL.len());
            assert!(
                declared
                    .protections
                    .iter()
                    .all(|r| r.instances.is_present() && r.builds.is_present()),
                "{declared:?}"
            );
            let given = vec![("fake".to_owned(), fake)];
            let app = startup::build_with_backends(
                config,
                Some(metrics),
                clock.clone(),
                openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                Arc::new(openseat_dispatch::SystemClock::new()),
                given,
            )
            .await
            .unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            set_password(&app, "admin", &otp).await;
            app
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
            _dir: dir,
            port,
            app,
            clock,
            fake,
            exporter,
            meters,
            _stop: stop,
        }
    }

    /// The `openseat.sign_in.attempts` counts by provider and outcome.
    fn attempts(&self) -> BTreeMap<(String, String), u64> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        self.meters.force_flush().unwrap();
        let mut seen = BTreeMap::new();
        for resource in self.exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    if metric.name() != "openseat.sign_in.attempts" {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                        panic!("not a counter");
                    };
                    for point in sum.data_points() {
                        let attr = |key: &str| {
                            point
                                .attributes()
                                .find(|kv| kv.key.as_str() == key)
                                .map(|kv| kv.value.to_string())
                                .unwrap_or_default()
                        };
                        seen.insert((attr("openseat.provider"), attr("outcome")), point.value());
                    }
                }
            }
        }
        seen
    }

    fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    /// A browser at this machine, or behind the trusted proxy at `from`
    /// over HTTPS.
    fn browser(&self, from: Option<&'static str>) -> Browser<'_> {
        Browser {
            world: self,
            jar: Jar::default(),
            from,
            https: from.is_some(),
        }
    }

    fn token(&self, json: &str, from: Option<&str>, https: bool) -> Reply {
        let mut headers = vec![("Content-Type", "application/json")];
        if let Some(from) = from {
            headers.push(("X-Forwarded-For", from));
        }
        if https {
            headers.push(("X-Forwarded-Proto", "https"));
        }
        http(
            self.port,
            "POST",
            &self.host(),
            "/api/v1/auth/token",
            &headers,
            Some(json.as_bytes()),
        )
    }

    /// Every recorded event, as text.
    fn events(&self) -> String {
        self.runtime.block_on(async {
            self.app.events.flush().await;
            let events = self.app.store.list_events(None, None, 1000).await.unwrap();
            events
                .iter()
                .map(|e| format!("{} {} {:?}\n", e.kind, e.detail, e.source_addr))
                .collect()
        })
    }

    fn device_start(&self) -> (String, String) {
        let reply = http(
            self.port,
            "POST",
            &self.host(),
            "/api/v1/auth/device",
            &[("Content-Type", "application/json")],
            Some(b"{\"label\":\"laptop\",\"scopes\":[\"read\",\"deploy\",\"run\",\"admin\"]}"),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        let json = reply.json();
        (
            json["device_code"].as_str().unwrap().to_owned(),
            json["user_code"].as_str().unwrap().to_owned(),
        )
    }

    fn device_poll(&self, device_code: &str) -> Reply {
        http(
            self.port,
            "POST",
            &self.host(),
            "/api/v1/auth/device/token",
            &[("Content-Type", "application/json")],
            Some(format!("{{\"device_code\":\"{device_code}\"}}").as_bytes()),
        )
    }
}

async fn set_password(app: &App, user: &str, otp: &str) {
    let client: IpAddr = [127, 0, 0, 1].into();
    let request = TokenRequest {
        username: user.to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin: false,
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
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", openseat_types::api::encode_segment(value)))
        .collect::<Vec<_>>()
        .join("&")
}

struct Browser<'a> {
    world: &'a World,
    jar: Jar,
    from: Option<&'static str>,
    https: bool,
}

impl Browser<'_> {
    fn request(&mut self, method: &str, path: &str, body: Option<&str>) -> Reply {
        let cookies = self.jar.header();
        let origin = if self.https {
            format!("https://{}", self.world.host())
        } else {
            self.world.origin()
        };
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !cookies.is_empty() {
            headers.push(("Cookie", &cookies));
        }
        if body.is_some() {
            headers.push(("Origin", &origin));
            headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        }
        if let Some(from) = self.from {
            headers.push(("X-Forwarded-For", from));
        }
        if self.https {
            headers.push(("X-Forwarded-Proto", "https"));
        }
        let reply = http(
            self.world.port,
            method,
            &self.world.host(),
            path,
            &headers,
            body.map(str::as_bytes),
        );
        self.jar.take(&reply);
        reply
    }

    fn post(&mut self, path: &str, form: &[(&str, &str)]) -> Reply {
        self.request("POST", path, Some(&form_encode(form)))
    }

    fn host_sign_in(&mut self, user: &str, password: &str) -> Reply {
        self.post(
            "/auth/signin/host",
            &[("username", user), ("password", password), ("return", "/")],
        )
    }

    fn signed_in_as(&mut self) -> Option<String> {
        let page = self.request("GET", "/", None);
        let text = page.text();
        let (_, rest) = text.split_once("signed in as <strong>")?;
        rest.split_once("</strong>").map(|(n, _)| n.to_owned())
    }

    fn has_cookie(&self, base: &str) -> bool {
        self.jar.has(base) || self.jar.has(&format!("__Host-{base}"))
    }
}

#[test]
fn the_form_signs_a_host_account_in_with_its_mapped_groups() {
    let world = World::start(true);
    let mut browser = world.browser(None);
    let page = browser.request("GET", "/auth/signin", None);
    let text = page.text();
    assert!(text.contains("action=\"/auth/signin/host\""), "{text}");
    assert!(text.contains("This server"), "{text}");
    // The provider of host accounts is a form, not a link.
    assert!(!text.contains("href=\"/auth/signin/host"), "{text}");

    let reply = browser.host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(reply.header("location"), Some("/"));
    assert!(browser.has_cookie("openseat_session"));
    assert!(browser.has_cookie("openseat_known"));
    let known = reply
        .headers
        .iter()
        .find(|(n, v)| n.eq_ignore_ascii_case("set-cookie") && v.contains("openseat_known="))
        .map(|(_, v)| v.clone())
        .unwrap();
    assert!(
        known.contains("HttpOnly") && known.contains("Max-Age=7776000"),
        "{known}"
    );
    assert_eq!(browser.signed_in_as().as_deref(), Some("alice"));
    let groups = world.runtime.block_on(async {
        let alice = world
            .app
            .store
            .user_by_name("alice")
            .await
            .unwrap()
            .unwrap();
        world.app.store.list_groups_of_user(alice.id).await.unwrap()
    });
    let names: Vec<_> = groups.iter().map(|g| g.name.clone()).collect();
    assert_eq!(names, ["devs"]);

    // Refusals: one message for all, and the program is not asked about
    // what it would refuse.
    let mut other = world.browser(None);
    let wrong = other.host_sign_in("alice", "not the password");
    assert_eq!(wrong.status, 401, "{}", wrong.text());
    assert!(wrong.text().contains("The user name or password is wrong."));
    assert!(!other.has_cookie("openseat_session"));
    let asked = world.fake.asked();
    for (name, password) in [("alice", ""), ("root", HOST_PASSWORD), ("a b", "x")] {
        let reply = other.host_sign_in(name, password);
        assert_eq!(reply.status, 401, "{name}: {}", reply.text());
    }
    assert_eq!(world.fake.asked(), asked);

    // The password reaches no event and no page.
    let events = world.events();
    assert!(events.contains("sign_in.succeeded"), "{events}");
    assert!(events.contains("sign_in.failed"), "{events}");
    assert!(!events.contains(HOST_PASSWORD), "{events}");
    assert!(!events.contains("not the password"), "{events}");
    assert!(!events.contains('\u{7}'), "{events}");
    assert!(!wrong.text().contains("not the password"));
}

/// With the dashboard on, a host account's sign-in ends where one with a
/// password does, and the page of a refused one may lead there (FE-37).
#[test]
fn a_publisher_with_a_host_account_lands_on_the_dashboard() {
    for role in ["publisher", "viewer"] {
        let world = World::start_as(
            true,
            &format!("default_role = \"{role}\"\n"),
            "[dashboard]\nenabled = true\nhost = \"dash.test\"\n",
        );
        let dashboard = format!("http://dash.test:{}", world.port);
        let mut browser = world.browser(None);
        let wrong = browser.host_sign_in("alice", "not the password");
        assert_eq!(wrong.status, 401, "{}", wrong.text());
        let policy = wrong.header("content-security-policy").unwrap();
        assert!(policy.ends_with(&format!(" {dashboard}")), "{policy}");
        let reply = browser.host_sign_in("alice", HOST_PASSWORD);
        assert_eq!(reply.status, 303, "{}", reply.text());
        let landing = if role == "publisher" {
            format!("{dashboard}/")
        } else {
            "/".to_owned()
        };
        assert_eq!(reply.header("location"), Some(&*landing), "{role}");
        let kept = world.browser(None).post(
            "/auth/signin/host",
            &[
                ("username", "alice"),
                ("password", HOST_PASSWORD),
                ("return", "/auth/account"),
            ],
        );
        assert_eq!(kept.header("location"), Some("/auth/account"), "{role}");
    }
}

#[test]
fn a_host_password_over_plain_http_from_another_machine_is_refused_unread() {
    let world = World::start(true);
    let mut browser = world.browser(None);
    browser.from = Some("203.0.113.5");
    let reply = browser.host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.text().contains("HTTPS"));
    let token = world.token(
        &format!(
            "{{\"username\":\"alice\",\"password\":\"{HOST_PASSWORD}\",\"label\":\"x\",\
             \"provider\":\"host\"}}"
        ),
        Some("203.0.113.5"),
        false,
    );
    assert_eq!(token.status, 400, "{}", token.text());
    // A proxy on this machine that is not listed as trusted: the peer is
    // loopback, but a forwarding header says the request came from
    // elsewhere. The derived client address alone looks local.
    for header in ["X-Real-IP", "Forwarded", "X-Forwarded-Proto"] {
        let value = if header == "X-Forwarded-Proto" {
            "http"
        } else {
            "203.0.113.5"
        };
        let body = form_encode(&[
            ("username", "alice"),
            ("password", HOST_PASSWORD),
            ("return", "/"),
        ]);
        let origin = world.origin();
        let reply = http(
            world.port,
            "POST",
            &world.host(),
            "/auth/signin/host",
            &[
                ("Origin", &origin),
                ("Content-Type", "application/x-www-form-urlencoded"),
                (header, value),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 400, "{header}: {}", reply.text());
    }
    assert_eq!(world.fake.asked(), 0);
}

#[test]
fn a_throttled_exchange_says_when_and_a_token_of_the_account_passes_it() {
    let world = World::start(true);
    let body = format!(
        "{{\"username\":\"alice\",\"password\":\"{HOST_PASSWORD}\",\"label\":\"laptop\",\
         \"provider\":\"host\"}}"
    );
    let reply = world.token(&body, None, false);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let token = reply.json()["token"].as_str().unwrap().to_owned();
    // The name is held back after failures from many addresses.
    let wrong = body.replace(HOST_PASSWORD, "a guess");
    for n in 1..=11 {
        let _ = world.token(&wrong, Some(&format!("203.0.113.{n}")), true);
    }
    let reply = world.token(&body, Some("192.0.2.9"), true);
    assert_eq!(reply.status, 429, "{}", reply.text());
    // The wait is in the body and in `Retry-After`.
    let seconds = reply.json()["detail"]["retry_after_seconds"]
        .as_u64()
        .unwrap();
    assert_eq!(
        reply.header("retry-after"),
        Some(seconds.to_string().as_str())
    );
    assert!(
        reply.text().contains("through the browser still works"),
        "{}",
        reply.text()
    );
    // The CLI's stored token of the account stands for a known browser.
    let bearer = format!("Bearer {token}");
    let reply = http(
        world.port,
        "POST",
        &world.host(),
        "/api/v1/auth/token",
        &[
            ("Content-Type", "application/json"),
            ("X-Forwarded-For", "192.0.2.9"),
            ("X-Forwarded-Proto", "https"),
            ("Authorization", &bearer),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
}

#[test]
fn signing_out_forgets_the_browser_for_the_account() {
    let world = World::start(true);
    let mut browser = world.browser(None);
    assert_eq!(browser.host_sign_in("alice", HOST_PASSWORD).status, 303);
    assert!(browser.has_cookie("openseat_known"));
    let reply = browser.post("/auth/signout", &[]);
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert!(!browser.has_cookie("openseat_session"));
    assert!(!browser.has_cookie("openseat_known"));
}

#[test]
fn the_password_exchange_gives_a_token_for_a_host_account() {
    let world = World::start(true);
    let body = format!(
        "{{\"username\":\"alice\",\"password\":\"{HOST_PASSWORD}\",\"label\":\"laptop\",\
         \"provider\":\"host\"}}"
    );
    let reply = world.token(&body, None, false);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.json()["token"].as_str().is_some());
    // `admin` needs the role.
    let admin = body.replace("\"provider\"", "\"admin\":true,\"provider\"");
    assert_eq!(world.token(&admin, None, false).status, 403);
    let wrong = body.replace(HOST_PASSWORD, "wrong one");
    let reply = world.token(&wrong, None, false);
    assert_eq!(reply.status, 401, "{}", reply.text());
    assert_eq!(reply.json()["code"], "auth.invalid_credentials");
    // A provider that is not of host accounts.
    let other = body.replace("\"host\"", "\"corp\"");
    assert_eq!(world.token(&other, None, false).status, 404);
    // Without `provider`, the local accounts as before.
    let local = format!("{{\"username\":\"admin\",\"password\":\"{PASSWORD}\",\"label\":\"x\"}}");
    assert_eq!(world.token(&local, None, false).status, 200);
}

#[test]
fn the_counters_of_a_name_and_of_an_address_hold_back_guessing() {
    let world = World::start(true);
    let addresses: Vec<&'static str> = (1..=11)
        .map(|n| &*Box::leak(format!("203.0.113.{n}").into_boxed_str()))
        .collect();
    // A browser that signed in before.
    let mut known = world.browser(Some("198.51.100.200"));
    assert_eq!(known.host_sign_in("alice", HOST_PASSWORD).status, 303);
    // Ten failures for one name from ten addresses. The tenth, the last
    // free one, starts the name's delay and says so.
    for (n, from) in addresses[..10].iter().enumerate() {
        let reply = world.browser(Some(from)).host_sign_in("alice", "guess");
        let expected = if n == 9 { 429 } else { 401 };
        assert_eq!(reply.status, expected, "{n}: {}", reply.text());
    }
    // The eleventh is held back, even with the right password.
    let reply = world
        .browser(Some(addresses[10]))
        .host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 429, "{}", reply.text());
    assert!(reply.header("retry-after").is_some());
    // The known browser is not.
    assert_eq!(known.host_sign_in("alice", HOST_PASSWORD).status, 303);
    // After the delay, the name signs in from a fresh address.
    world.clock.0.fetch_add(10 * 60_000, Ordering::Relaxed);
    let reply = world
        .browser(Some("192.0.2.77"))
        .host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 303, "{}", reply.text());

    // Twenty failures for twenty names from one address: the twenty-first
    // attempt from there is held back.
    let mut one = world.browser(Some("192.0.2.200"));
    for n in 0..20 {
        let reply = one.host_sign_in(&format!("user{n}"), "guess");
        assert!(
            reply.status == 401 || reply.status == 429,
            "{}",
            reply.text()
        );
    }
    let reply = one.host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 429, "{}", reply.text());
    // A success cleared the name's counters, not the address's.
    let events = world.events();
    assert!(events.contains("sign_in.throttled"), "{events}");
}

#[test]
fn a_renamed_or_reused_host_account_is_an_account_mismatch() {
    let world = World::start(true);
    let mut browser = world.browser(None);
    assert_eq!(browser.host_sign_in("alice", HOST_PASSWORD).status, 303);
    world.fake.add(account(1000, "alicia", &["developers"]));
    let reply = world.browser(None).host_sign_in("alicia", HOST_PASSWORD);
    assert_eq!(reply.status, 403, "{}", reply.text());
    world.fake.add(account(2000, "alice", &["developers"]));
    let reply = world.browser(None).host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(world.events().contains("sign_in.account_mismatch"));
}

#[test]
fn without_the_program_sign_in_is_unavailable_and_the_local_administrator_signs_in() {
    let world = World::start(true);
    std::fs::remove_file(&world.fake.socket).unwrap();
    let reply = world.browser(None).host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 503, "{}", reply.text());
    // One sentence for the visitor; the socket and the reason are for the
    // Hub's log.
    let text = reply.text();
    assert!(text.contains("not available at the moment"), "{text}");
    assert!(!text.contains("pam.sock"), "{text}");
    assert!(!text.contains("cannot be reached"), "{text}");
    let body = format!(
        "{{\"username\":\"alice\",\"password\":\"{HOST_PASSWORD}\",\"label\":\"x\",\
         \"provider\":\"host\"}}"
    );
    let token = world.token(&body, None, false);
    assert_eq!(token.status, 503, "{}", token.text());
    assert!(!token.text().contains("pam.sock"), "{}", token.text());
    let mut admin = world.browser(None);
    let reply = admin.post(
        "/auth/signin",
        &[
            ("username", "admin"),
            ("password", PASSWORD),
            ("return", "/"),
        ],
    );
    assert_eq!(reply.status, 303, "{}", reply.text());
}

#[test]
fn an_administrator_grants_the_admin_scope_with_the_host_password_typed_again() {
    let world = World::start(true);
    let mut browser = world.browser(None);
    assert_eq!(browser.host_sign_in("alice", HOST_PASSWORD).status, 303);
    world.runtime.block_on(async {
        let mut alice = world
            .app
            .store
            .user_by_name("alice")
            .await
            .unwrap()
            .unwrap();
        alice.role = openseat_store::model::ServerRole::Admin;
        world.app.store.update_user(&alice).await.unwrap();
    });
    let (device_code, user_code) = world.device_start();
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    let text = page.text();
    assert!(text.contains("host account <code>alice</code>"), "{text}");
    assert!(text.contains("name=\"password\""), "{text}");
    let reply = browser.post(
        "/auth/device",
        &[
            ("user_code", &user_code),
            ("action", "approve"),
            ("password", "guess"),
        ],
    );
    assert_eq!(reply.status, 401, "{}", reply.text());
    let reply = browser.post(
        "/auth/device",
        &[
            ("user_code", &user_code),
            ("action", "approve"),
            ("password", HOST_PASSWORD),
        ],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 200, "{}", poll.text());
    assert!(poll.json()["scopes"].to_string().contains("admin"));
}

#[test]
fn a_hub_without_a_pam_provider_shows_no_host_form_and_has_no_such_address() {
    let world = World::start(false);
    let mut browser = world.browser(None);
    let page = browser.request("GET", "/auth/signin", None);
    assert!(!page.text().contains("/auth/signin/"), "{}", page.text());
    let reply = browser.host_sign_in("alice", HOST_PASSWORD);
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(world.fake.asked(), 0);
}

#[test]
fn host_sign_ins_are_counted_by_outcome_and_the_meta_names_the_kind() {
    let world = World::start(true);
    // The form: one success, one wrong password.
    let mut browser = world.browser(None);
    assert_eq!(browser.host_sign_in("alice", HOST_PASSWORD).status, 303);
    let mut other = world.browser(None);
    assert_eq!(other.host_sign_in("alice", "not the password").status, 401);
    // The password exchange: one success, and a provider that is not of
    // host accounts, which is not counted under a name nobody configured.
    let body = format!(
        "{{\"username\":\"alice\",\"password\":\"{HOST_PASSWORD}\",\"label\":\"laptop\",\
         \"provider\":\"host\"}}"
    );
    assert_eq!(world.token(&body, None, false).status, 200);
    let other_provider = body.replace("\"host\"", "\"corp\"");
    assert_eq!(world.token(&other_provider, None, false).status, 404);
    // The local exchange is counted as before.
    let local = format!("{{\"username\":\"admin\",\"password\":\"{PASSWORD}\",\"label\":\"x\"}}");
    assert_eq!(world.token(&local, None, false).status, 200);
    // The password typed again for the `admin` scope.
    world.runtime.block_on(async {
        let mut alice = world
            .app
            .store
            .user_by_name("alice")
            .await
            .unwrap()
            .unwrap();
        alice.role = openseat_store::model::ServerRole::Admin;
        world.app.store.update_user(&alice).await.unwrap();
    });
    let (_, user_code) = world.device_start();
    let reply = browser.post(
        "/auth/device",
        &[
            ("user_code", &user_code),
            ("action", "approve"),
            ("password", HOST_PASSWORD),
        ],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());

    let counts = world.attempts();
    let count = |provider: &str, outcome: &str| {
        counts
            .get(&(provider.to_owned(), outcome.to_owned()))
            .copied()
            .unwrap_or_default()
    };
    assert_eq!(count("host", "succeeded"), 3, "{counts:?}");
    assert_eq!(count("host", "refused"), 1, "{counts:?}");
    assert!(count("local", "succeeded") >= 1, "{counts:?}");
    assert!(
        counts
            .keys()
            .all(|(provider, _)| provider == "host" || provider == "local"),
        "{counts:?}"
    );

    // The addresses of the other kinds do not answer for host accounts.
    for path in [
        "/auth/signin/host",
        "/auth/callback/host?state=x&code=y",
        "/auth/saml/host/metadata",
    ] {
        let reply = http(world.port, "GET", &world.host(), path, &[], None);
        assert_eq!(reply.status, 404, "{path}: {}", reply.text());
    }

    // `GET /api/v1/meta` names the kind of the provider.
    let meta = http(world.port, "GET", &world.host(), "/api/v1/meta", &[], None);
    assert_eq!(meta.status, 200, "{}", meta.text());
    let providers = &meta.json()["providers"];
    assert_eq!(providers[0]["id"], "host", "{providers}");
    assert_eq!(providers[0]["kind"], "pam", "{providers}");
}
