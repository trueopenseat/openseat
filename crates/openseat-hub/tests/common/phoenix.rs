//! A Phoenix LiveView project on a real Hub (EL6), for
//! `e2e_browser_elixir.rs` on the `process` backend and
//! `e2e_systemd_elixir.rs` on `systemd`.
//!
//! The project is `tests/fixtures/elixir-phoenix`, which `mix phx.new`
//! wrote. Its packages come from hex.pm and github.com, through the Hub's
//! own build proxy, and its assets are built by the real esbuild and
//! tailwind: these are the only tests of Elixir that need the internet.
//! `OPENSEAT_SKIP_PHOENIX_TESTS=1` skips them and says so.
//!
//! The Hub is the program `openseat-hub`, with `openseat-mix` where the
//! packages of a release put it and the build proxy as it is. It serves TLS
//! itself, because a Phoenix project in production sends a visitor of plain
//! HTTP to `https`. The certificate is the test's own: the client trusts it
//! through `SSL_CERT_FILE`, and the browser accepts it.

use crate::browser::{drive, require_playwright, skipped};
use crate::common::{
    ADMIN_PASSWORD, CONTENT_DOMAIN, Hub, Ran, Reply, TestBackend, cli_command, exchange,
    hub_binary, run, test_backend, typed_project, wait_for_units,
};
use crate::elixir::{TestElixir, elixir_toolchain};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub const SKIP: &str = "OPENSEAT_SKIP_PHOENIX_TESTS";
pub const SPACE: &str = "hello";
/// Where the builds of these tests fetch from.
const PACKAGE_HOSTS: [&str; 2] = ["repo.hex.pm", "github.com"];
/// The time a stop is given: longer than any stop here takes, so that what
/// ends sooner was not killed.
pub const STOP_GRACE: Duration = Duration::from_secs(40);

/// The `stop_grace` of a project that sets none.
const DEFAULT_GRACE: Duration = Duration::from_secs(10);

/// Two instances from the start, each new visitor on the emptier one.
pub const TWO_INSTANCES: &str =
    "\n[capacity]\nmin_instances = 2\nmax_instances = 2\nassignment = \"spread\"\n";

/// An instance that is replaced ends its visitors' sessions soon.
pub fn soon_replaced() -> String {
    format!(
        "\n[capacity]\ndrain_timeout = \"2s\"\nstop_grace = \"{}s\"\n",
        STOP_GRACE.as_secs()
    )
}

/// What the tests build with.
pub struct Tools {
    pub elixir: TestElixir,
    esbuild: PathBuf,
    tailwind: PathBuf,
    /// A build keeps every processor busy for a minute, so the tests of a
    /// program take turns.
    _turn: MutexGuard<'static, ()>,
}

static TURN: Mutex<()> = Mutex::new(());

/// The tools of the tests, or `None` after a line that says the test is
/// skipped. Fails with the way out when something is missing.
pub fn tools(test: &str) -> Option<Tools> {
    if std::env::var(SKIP).as_deref() == Ok("1") {
        eprintln!("SKIPPED: {SKIP}=1, so no Phoenix project was built: {test}");
        println!("SKIPPED: {SKIP}=1");
        return None;
    }
    let elixir = elixir_toolchain(test)?;
    let named = |name: &str| {
        let path = std::env::var_os(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                panic!(
                    "{test}: `{name}` is not set; `scripts/install-elixir.sh` installs the \
                     program and prints it, or set {SKIP}=1 to leave these tests out"
                )
            });
        assert!(path.is_file(), "{name}: no file `{}`", path.display());
        path.canonicalize().unwrap()
    };
    let tools = Tools {
        elixir,
        esbuild: named("OPENSEAT_TEST_ESBUILD"),
        tailwind: named("OPENSEAT_TEST_TAILWIND"),
        // A test that failed in its turn left nothing that matters here.
        _turn: TURN.lock().unwrap_or_else(PoisonError::into_inner),
    };
    let mix = Path::new(openseat_exec::env::MIX_PROGRAM);
    assert!(
        mix.is_file(),
        "{test}: the Hub runs `{0}`, which a package of a release installs, and it is not there. \
         On a test machine: `sudo install -D target/debug/openseat-mix {0}`",
        mix.display()
    );
    let built = hub_binary().with_file_name("openseat-mix");
    let same = |a: &Path, b: &Path| matches!((std::fs::read(a), std::fs::read(b)), (Ok(a), Ok(b)) if a == b);
    assert!(
        same(&built, mix),
        "{test}: the Hub runs `{}`, which is not the program of this checkout, `{}`. Build that \
         with `cargo build -p openseat-mix`; put it there if a test did so before, and never over \
         an installation's: then run this test on another machine",
        mix.display(),
        built.display()
    );
    // The Hub's proxy connects by itself, so the test does too.
    for host in PACKAGE_HOSTS {
        let reached = (host, 443)
            .to_socket_addrs()
            .map_err(|e| e.to_string())
            .and_then(|all| {
                let mut why = "no address".to_owned();
                for address in all {
                    match TcpStream::connect_timeout(&address, Duration::from_secs(15)) {
                        Ok(_) => return Ok(()),
                        Err(e) => why = format!("{address}: {e}"),
                    }
                }
                Err(why)
            });
        if let Err(why) = reached {
            panic!(
                "{test}: this test fetches packages from {host}, and port 443 there cannot be \
                 reached ({why}). It needs the internet; set {SKIP}=1 to leave it out"
            );
        }
    }
    Some(tools)
}

/// `tools`, for a test that also needs the browser.
pub fn with_a_browser(tools: Option<Tools>) -> Option<Tools> {
    let tools = tools?;
    if skipped() {
        return None;
    }
    require_playwright();
    Some(tools)
}

/// `tool-1.2.3`, as `scripts/install-elixir.sh` names the programs: they are
/// not asked, since tailwind takes `--version` for a build that never ends.
fn version_of(tool: &Path) -> String {
    let name = tool.file_name().unwrap().to_string_lossy();
    let (_, version) = name
        .rsplit_once('-')
        .unwrap_or_else(|| panic!("`{name}` does not end with its version"));
    version.to_owned()
}

impl Tools {
    /// `config`, which `common` wrote, for a Hub that builds these projects.
    pub fn configure(&self, config: &str) -> String {
        let hosts = PACKAGE_HOSTS.map(|h| format!("\"{h}\""));
        let mut config = if config.contains("allowed_hosts = [") {
            for host in &hosts {
                assert!(
                    config.contains(host.as_str()),
                    "the host's `repositories.allowed_hosts` must hold {host}"
                );
            }
            config.to_owned()
        } else {
            format!(
                "{config}\n[repositories]\nallowed_hosts = [{}]\n",
                hosts.join(", ")
            )
        };
        let output = Command::new(&self.elixir.elixir)
            .arg("--short-version")
            .env_clear()
            .env(
                "PATH",
                format!("{}/bin:/usr/bin:/bin", self.elixir.erlang.display()),
            )
            .env("LANG", "C.UTF-8")
            .output()
            .unwrap();
        config.push_str(&format!(
            "\n[[interpreters.elixir]]\nversion = \"{}\"\npath = \"{}\"\nerlang = \"{}\"\n\
             mix_home = \"{}\"\n",
            String::from_utf8(output.stdout).unwrap().trim(),
            self.elixir.elixir.canonicalize().unwrap().display(),
            self.elixir.erlang.canonicalize().unwrap().display(),
            self.elixir.mix_home.canonicalize().unwrap().display(),
        ));
        for (name, path) in [("esbuild", &self.esbuild), ("tailwind", &self.tailwind)] {
            config.push_str(&format!(
                "\n[[elixir.tools]]\nname = \"{name}\"\nversion = \"{}\"\npath = \"{}\"\n",
                version_of(path),
                path.display()
            ));
        }
        config
    }
}

/// A Hub that serves TLS, with the project deployed in the space `hello`.
pub struct Site {
    pub hub: Hub,
    pub dir: PathBuf,
    cert: PathBuf,
    /// `host:port` of the space, and the path it is served under, which is
    /// empty on a host of its own.
    host: String,
    base: String,
}

impl Drop for Site {
    /// The clean-up of `common` speaks plain HTTP, which this Hub does not.
    fn drop(&mut self) {
        if test_backend() != TestBackend::Process {
            let deleted = self.cli(&["delete", "--space", SPACE, "--yes"], None);
            eprintln!("clean-up: {}", deleted.all().trim());
            wait_for_units();
        }
    }
}

impl Site {
    /// Starts the Hub and deploys the project. `more` is added to its
    /// `openseat.toml`.
    pub fn deployed(tools: &Tools, more: &str) -> Site {
        let hub = Hub::new();
        let host = hub.space_host(SPACE);
        Site::start(tools, more, hub, host, String::new(), |_| {})
    }

    /// The same on a Hub in `same-origin` mode, where the space is under a
    /// path of the Hub's host. `change` gets the directory of the project
    /// before it is deployed.
    pub fn under_a_path(tools: &Tools, more: &str, change: impl FnOnce(&Path)) -> Site {
        let hub = Hub::with_content("mode = \"same-origin\"\nallow_insecure_same_origin = true\n");
        let host = hub.hub_host();
        Site::start(tools, more, hub, host, format!("/s/{SPACE}"), change)
    }

    fn start(
        tools: &Tools,
        more: &str,
        mut hub: Hub,
        host: String,
        base: String,
        change: impl FnOnce(&Path),
    ) -> Site {
        let root = hub.dir.path().to_owned();
        let made = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            format!("*.{CONTENT_DOMAIN}"),
        ])
        .unwrap();
        let cert = root.join("tls.pem");
        std::fs::write(&cert, made.cert.pem()).unwrap();
        let key = root.join("tls.key");
        std::fs::write(&key, made.key_pair.serialize_pem()).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let tls = format!(
            "tls_cert = \"{}\"\ntls_key = \"{}\"\n",
            cert.display(),
            key.display()
        );
        let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
        // Under a path the Hub's own certificate serves the space too.
        let of_content = if base.is_empty() { &*tls } else { "" };
        for (from, to) in [
            ("allow_insecure_cookies = true\n", String::new()),
            ("[server]\n", format!("[server]\n{tls}")),
            ("[content]\n", format!("[content]\n{of_content}")),
        ] {
            assert_eq!(config.matches(from).count(), 1, "`{from}` in\n{config}");
            config = config.replace(from, &to);
        }
        std::fs::write(hub.config_path(), tools.configure(&config)).unwrap();

        let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
        hub.start_until(|hub| hub.log().contains("listening on"));
        let dir = typed_project(&hub, "elixir-phoenix", SPACE, "elixir", more);
        change(&dir);
        let site = Site {
            hub,
            dir,
            cert,
            host,
            base,
        };
        let server = site.origin();
        let login = [
            "login",
            "--server",
            &server,
            "--username",
            "admin",
            "--password-stdin",
            "--admin",
        ];
        site.cli(&login, Some(&format!("{otp}\n{ADMIN_PASSWORD}\n")))
            .ok();
        let first = site.deploy();
        for expected in [
            "repo.hex.pm",
            "github.com",
            match test_backend() {
                TestBackend::Process => "compile  this backend does not close the network",
                TestBackend::Systemd | TestBackend::Podman => "compile  network closed",
            },
            // What the assets' own programs say.
            "tailwindcss v4",
            "app.js",
        ] {
            assert!(
                first.all().contains(expected),
                "no `{expected}` in\n{}",
                first.all()
            );
        }
        site
    }

    pub fn origin(&self) -> String {
        format!("https://localhost:{}", self.hub.port)
    }

    pub fn space_origin(&self) -> String {
        format!("https://{}", self.host)
    }

    /// The client, as the administrator, in the project's directory.
    pub fn cli(&self, args: &[&str], stdin: Option<&str>) -> Ran {
        let mut command = cli_command(&self.hub.dir.path().join("cli/admin"), args);
        command
            .current_dir(&self.dir)
            .env("SSL_CERT_FILE", &self.cert)
            .env_remove("SSL_CERT_DIR");
        run(command, stdin)
    }

    pub fn deploy(&self) -> Ran {
        let since = Instant::now();
        let ran = self.cli(&["deploy"], None).ok();
        eprintln!("MEASURED: a deployment took {:?}", since.elapsed());
        eprintln!("{}", ran.all());
        ran
    }

    /// A new version of the project, whose page says `version`.
    pub fn deploy_version(&self, version: &str) {
        new_version(&self.dir.join("mix.exs"), version);
        self.deploy();
    }

    fn connect(
        &self,
        server_name: &str,
    ) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_file_iter(&self.cert).unwrap() {
            roots.add(cert.unwrap()).unwrap();
        }
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let name = ServerName::try_from(server_name.to_owned()).unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let tcp = TcpStream::connect(("127.0.0.1", self.hub.port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        rustls::StreamOwned::new(conn, tcp)
    }

    fn connect_to_the_space(&self) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        self.connect(self.host.rsplit_once(':').unwrap().0)
    }

    /// `GET path` of the application, as the administrator.
    pub fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let bearer = format!("Bearer {}", self.hub.token("admin"));
        let mut all = vec![("Authorization", bearer.as_str())];
        all.extend_from_slice(headers);
        exchange(
            &mut self.connect_to_the_space(),
            "GET",
            &self.host,
            &format!("{}{path}", self.base),
            &all,
            None,
        )
    }

    /// The status of the answer to LiveView's WebSocket from a page of
    /// `origin`.
    pub fn socket_from(&self, origin: &str) -> String {
        let mut stream = self.connect_to_the_space();
        write!(
            stream,
            "GET {}/live/websocket?vsn=2.0.0 HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\n\
             Authorization: Bearer {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            self.base,
            self.host,
            self.hub.token("admin"),
        )
        .unwrap();
        let mut head = [0; 12];
        stream.read_exact(&mut head).unwrap();
        String::from_utf8_lossy(&head).into_owned()
    }

    /// `GET` of the Hub's API, as the administrator.
    pub fn api(&self, path: &str) -> Value {
        let bearer = format!("Bearer {}", self.hub.token("admin"));
        let reply = exchange(
            &mut self.connect("localhost"),
            "GET",
            &self.hub.hub_host(),
            path,
            &[("Authorization", &bearer)],
            None,
        );
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
        reply.json()
    }

    /// The ids of the instances that are ready.
    pub fn ready(&self) -> Vec<String> {
        let all = self.api(&format!("/api/v1/spaces/{SPACE}/instances"));
        all["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["state"] == "ready")
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// What an instance wrote.
    pub fn log_of(&self, instance: &str) -> String {
        let path = self.hub.data_dir().join("logs/instances");
        std::fs::read_to_string(path.join(format!("{instance}.log"))).unwrap_or_default()
    }

    /// Runs a part of `tests/browser/phoenix.cjs`.
    pub fn browse(&self, part: &str) -> Value {
        let seen = drive(
            "phoenix.cjs",
            &json!({
                "part": part,
                "space": format!("{}{}", self.space_origin(), self.base),
                "user": "admin",
                "password": ADMIN_PASSWORD,
                "hosts": [format!("{SPACE}.{CONTENT_DOMAIN}")],
                "state": self.hub.dir.path().join("browser.json"),
                "opened": self.hub.dir.path().join("opened"),
                "stop": self.hub.dir.path().join("stop"),
            }),
            || {
                let instances = self.ready();
                let logs = instances.iter().map(|i| self.log_of(i));
                format!("{}\n{}", self.hub.log(), logs.collect::<String>())
            },
        );
        eprintln!("browser, {part}: {seen:#}");
        let mut objections = seen["console_errors"].as_array().unwrap().clone();
        if part == "held" {
            objections.retain(|said| !is_the_lost_connection(said.as_str().unwrap()));
        }
        assert_eq!(objections, Vec::<Value>::new(), "the browser objected");
        // Else the script no longer finds the limit it raises.
        assert!(seen["raised"].as_u64().unwrap() > 0, "{seen}");
        seen
    }
}

/// Whether the browser says that LiveView's own WebSocket was closed before it
/// was open, as it may when the instance of an open page ends. An answer that
/// refuses the connection (`Unexpected response code: 403`) is not that.
pub fn is_the_lost_connection(said: &str) -> bool {
    let address = format!("WebSocket connection to 'wss://{SPACE}.{CONTENT_DOMAIN}:");
    said.strip_prefix(&address)
        .and_then(|rest| rest.split_once("' failed: "))
        .is_some_and(|(rest, why)| {
            rest.contains("/live/websocket?")
                && [
                    "Connection closed before receiving a handshake response",
                    "WebSocket is closed before the connection is established.",
                ]
                .contains(&why)
        })
}

/// Ends the browser of `held` when the test fails beside it.
struct EndsTheBrowser(PathBuf);

impl Drop for EndsTheBrowser {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = std::fs::write(&self.0, "");
        }
    }
}

/// Waits until the replaced instance is gone, and checks that it ended by
/// itself on SIGTERM. `runs` says whether it still runs. It is killed
/// [`STOP_GRACE`] after it was asked to stop, which was after `asked`; and by
/// default a project has [`DEFAULT_GRACE`] from then on.
pub fn ends_on_sigterm(site: &Site, instance: &str, asked: Instant, runs: impl Fn() -> bool) {
    const SAYS: &str = "SIGTERM received - shutting down";
    // The last time that its log did not say so yet.
    let mut before = asked;
    while runs() {
        let now = Instant::now();
        if !site.log_of(instance).contains(SAYS) {
            before = now;
        }
        assert!(
            asked.elapsed() < STOP_GRACE,
            "{instance} was killed, not ended by SIGTERM:\n{}",
            site.log_of(instance)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let stop = before.elapsed();
    eprintln!(
        "MEASURED: ended {:?} after the restart, {stop:?} after SIGTERM",
        asked.elapsed()
    );
    let log = site.log_of(instance);
    assert!(log.contains(SAYS), "{log}");
    assert!(
        stop < DEFAULT_GRACE,
        "{instance} took {stop:?} to end: it would be killed after {DEFAULT_GRACE:?}\n{log}"
    );
}

/// Gives the project of `mix_exs` another version, which its page shows.
pub fn new_version(mix_exs: &Path, version: &str) {
    let text = std::fs::read_to_string(mix_exs).unwrap();
    std::fs::write(mix_exs, with_version(&text, version)).unwrap();
}

pub fn with_version(mix_exs: &str, version: &str) -> String {
    let from = "version: \"0.1.0\"";
    assert_eq!(mix_exs.matches(from).count(), 1, "{mix_exs}");
    mix_exs.replace(from, &format!("version: \"{version}\""))
}

/// The start of an instance's log holds nothing that a user would take for
/// a fault. One line for each instance is known and left out: `exqlite` 0.44 sets the journal
/// mode of a connection before its busy timeout, so in about one of forty
/// first starts the connections of one pool meet on the new file. The one that
/// fails connects again by itself. It happens without the Hub, and with one
/// instance.
fn starts_without_a_warning(log: &str) {
    let known = |line: &str| -> bool {
        line.contains("[error] Exqlite.Connection (")
            && line.ends_with("failed to connect: ** (Exqlite.Error) database is locked")
    };
    let first = log.lines().position(known);
    for (at, line) in log.lines().enumerate() {
        if Some(at) == first {
            continue;
        }
        for word in ["[warning]", "[error]", "[critical]", "warning:"] {
            assert!(!line.contains(word), "`{word}` in\n{log}");
        }
    }
    assert!(
        log.contains("Running HelloWeb.Endpoint with Bandit"),
        "{log}"
    );
}

/// The project answers, and its LiveView counts in a browser: over a
/// WebSocket, and by long polling where a network lets none through. There
/// are two instances, and each visitor stays with one.
pub fn counts(site: &Site) {
    let home = site.get("/", &[]);
    assert_eq!(home.status, 200, "{}", home.text());
    assert!(home.text().contains("Phoenix"), "{}", home.text());
    site.hub
        .wait_for("two instances", Duration::from_secs(120), || {
            (site.ready().len() == 2).then_some(())
        });
    let ready = site.ready();
    for instance in &ready {
        starts_without_a_warning(&site.log_of(instance));
    }

    let seen = site.browse("counts");
    for way in ["websocket", "longpoll"] {
        let seen = &seen[way];
        assert_eq!(seen["before"], "0", "{seen}");
        assert_eq!(seen["after"], "3", "{seen}");
        // One instance held the visitor over every load of the page.
        let instances = seen["instances"].as_array().unwrap();
        assert_eq!(instances.len(), 6, "{instances:?}");
        assert!(
            instances.iter().all(|i| *i == instances[0]),
            "{way}: {instances:?}"
        );
        let first = instances[0].as_str().unwrap();
        assert!(ready.iter().any(|i| i == first), "{first} of {ready:?}");
        assert_eq!(seen["failed"], json!([]), "{seen}");
    }
    assert_ne!(
        seen["websocket"]["instances"][0], seen["longpoll"]["instances"][0],
        "both visitors were given one instance"
    );
    let sockets = seen["websocket"]["sockets"].as_array().unwrap();
    let live = format!("wss://{}{}/live/websocket", site.host, site.base);
    assert!(
        sockets
            .iter()
            .any(|s| s.as_str().unwrap().starts_with(&live)),
        "{sockets:?}"
    );
    assert_eq!(seen["websocket"]["polls"], 0, "{seen}");
    assert_eq!(seen["longpoll"]["sockets"], json!([]), "{seen}");
    assert!(seen["longpoll"]["polls"].as_u64().unwrap() > 3, "{seen}");
}

/// A page of another origin gets no LiveView: neither over a WebSocket,
/// which the Hub refuses, nor by long polling, which the application does.
pub fn no_other_origin(site: &Site) {
    // Phoenix answers a poll with 200 and puts its own status in the body:
    // 410 begins a session.
    let poll = |origin: &str| {
        let reply = site.get("/live/longpoll?vsn=2.0.0", &[("Origin", origin)]);
        assert_eq!(reply.status, 200, "{origin}: {}", reply.text());
        reply.json()["status"].as_u64().unwrap()
    };
    let own = site.space_origin();
    assert_eq!(site.socket_from(&own), "HTTP/1.1 101");
    for other in [
        "https://elsewhere.example",
        &format!("https://other.{CONTENT_DOMAIN}:{}", site.hub.port),
        &site.origin(),
    ] {
        assert_eq!(site.socket_from(other), "HTTP/1.1 403", "{other}");
        assert_eq!(poll(other), 403, "{other}");
    }
    assert_eq!(poll(&own), 410);

    // A visitor with as many cookies as a server commonly takes.
    let cookie = format!("theme={}", "x".repeat(8000));
    let large = site.get("/counter", &[("Cookie", &cookie)]);
    assert_eq!(large.status, 200, "{}", large.text());
}

/// What a generated project changes to work under a path as well: the file,
/// what the generator wrote, and what replaces it. `docs/content-types.md`
/// shows the new lines.
const LINES_FOR_A_PATH: [(&str, &str, &str); 4] = [
    (
        "config/runtime.exs",
        r#"url: [host: host, port: 443, scheme: "https"],"#,
        r#"url: [host: host, port: 443, scheme: "https", path: System.get_env("OPENSEAT_BASE_PATH", "/")],"#,
    ),
    (
        "lib/hello_web/components/layouts/root.html.heex",
        r#"<meta name="csrf-token" content={get_csrf_token()} />"#,
        r#"<meta name="csrf-token" content={get_csrf_token()} />
    <meta name="live-path" content={HelloWeb.Endpoint.path("/live")} />"#,
    ),
    (
        "assets/js/app.js",
        r#"const liveSocket = new LiveSocket("/live", Socket, {"#,
        r#"const livePath = document.querySelector("meta[name='live-path']").getAttribute("content")
const liveSocket = new LiveSocket(livePath, Socket, {"#,
    ),
    (
        "lib/hello_web/components/layouts.ex",
        r#"<a href="/" "#,
        r#"<a href={~p"/"} "#,
    ),
];

/// Writes [`LINES_FOR_A_PATH`] into the project in `dir`.
pub fn change_for_a_path(dir: &Path) {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/content-types.md");
    let docs = std::fs::read_to_string(docs).unwrap();
    for (file, from, to) in LINES_FOR_A_PATH {
        for line in to.lines().filter(|line| !from.contains(line.trim())) {
            assert!(
                docs.contains(line.trim()),
                "the guide does not show `{line}`"
            );
        }
        let path = dir.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(from).count(), 1, "`{from}` in {file}");
        std::fs::write(&path, text.replace(from, to)).unwrap();
    }
}

/// The project under a path of the Hub's host: its files, its links, its
/// cookies and LiveView stay below the path.
pub fn works_under_a_path(site: &Site) {
    counts(site);
    let seen = site.browse("path");
    assert_eq!(
        seen["home"],
        format!("{}{}/", site.space_origin(), site.base)
    );
    assert_eq!(seen["broken_images"], json!([]), "{seen}");
    assert_eq!(seen["outside"], json!([]), "{seen}");
    // Another space of the same host gets no cookie of the application.
    let cookies = seen["cookies"].as_array().unwrap();
    let session = cookies.iter().find(|c| c["name"] == "_hello_key").unwrap();
    let path = session["path"].as_str().unwrap();
    assert!(path.starts_with(&site.base), "{session}");
}

/// The visitor of the signed session, and the table, outlive the instance
/// and the version. A page that is open meanwhile connects again by itself.
/// `replaced` is told the instance that the restart replaces, and when it was
/// asked for.
pub fn stays_signed_in(site: &Site, replaced: impl Fn(&Site, &str, Instant)) {
    let first = site.browse("visit");
    assert_eq!(first["visits"], "1", "{first}");
    let old = first["instance"].as_str().unwrap().to_owned();
    let asked = Instant::now();
    site.cli(&["restart", "--space", SPACE], None).ok();
    replaced(site, &old, asked);

    let restarted = site.browse("visit");
    assert_ne!(restarted["instance"], old.as_str(), "{restarted}");
    assert_eq!(restarted["visitor"], first["visitor"], "{restarted}");
    assert_eq!(restarted["visits"], "2", "{restarted}");
    assert_eq!(restarted["version"], "0.1.0", "{restarted}");

    let opened = site.hub.dir.path().join("opened");
    let held = std::thread::scope(|scope| {
        let _ends = EndsTheBrowser(site.hub.dir.path().join("stop"));
        let page = scope.spawn(|| site.browse("held"));
        site.hub
            .wait_for("the open page", Duration::from_secs(300), || {
                (opened.exists() || page.is_finished()).then_some(())
            });
        assert!(
            opened.exists(),
            "the browser ended before its page was open"
        );
        site.deploy_version("0.2.0");
        page.join().unwrap()
    });
    assert_eq!(held["before"]["version"], "0.1.0", "{held}");
    assert_eq!(held["after"]["version"], "0.2.0", "{held}");
    assert_eq!(held["after"]["visitor"], first["visitor"], "{held}");
    assert_eq!(
        held["counted"], "1",
        "the page does not count again: {held}"
    );

    let upgraded = site.browse("visit");
    assert_eq!(upgraded["version"], "0.2.0", "{upgraded}");
    assert_eq!(upgraded["visitor"], first["visitor"], "{upgraded}");
    let visits: u32 = upgraded["visits"].as_str().unwrap().parse().unwrap();
    assert!(visits > 2, "{upgraded}");
}
