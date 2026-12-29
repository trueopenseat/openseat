//! Stage 5, piece 5.1-C1: the `[database]` table at start, and the health
//! addresses.
//!
//! The real `openseat-hub` binary: with `PG*` variables, refused password
//! files and a password written in the configuration, every command that
//! opens a database refuses to start and says why, never with the secret.
//! Without `[database]` the Hub starts on SQLite in its data directory, as
//! before. `/.openseat-hub/live` and `/ready` answer on any host.

mod common;

use common::{free_port, http};
use openseat_hub::{listener, startup};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The variables of the design (P1), each with a value no output may show.
const PG_VARIABLES: [&str; 13] = [
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGDATABASE",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGAPPNAME",
    "PGOPTIONS",
];

const SECRET: &str = "Never-Shown-7f3a";

fn configuration(dir: &Path, port: u16, database: &str) -> String {
    format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{database}",
        dir.display()
    )
}

/// A `[database]` table for PostgreSQL on a local port where nothing
/// listens: a start that passes the checks is refused when it connects.
fn postgres(extra: &str) -> String {
    format!(
        "[database]\nkind = \"postgres\"\nhost = \"127.0.0.1\"\nport = {}\n{extra}",
        free_port()
    )
}

fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap()
}

/// The Hub binary with `args` and this configuration, with no `PG*`
/// variable but those given.
fn hub(config: &Path, args: &[&str], variables: &[(&str, &str)]) -> Command {
    let mut command = Command::new(common::hub_binary());
    common::outside_a_cluster(&mut command);
    command.args(args).arg("--config").arg(config);
    for name in PG_VARIABLES {
        command.env_remove(name);
    }
    for (name, value) in variables {
        command.env(name, value);
    }
    command.stdin(Stdio::null());
    command
}

/// Runs a command that must refuse at once, and gives all it printed.
#[track_caller]
fn refused(mut command: Command) -> String {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    assert!(!status.success(), "it ran: {all}");
    all
}

#[test]
fn each_pg_variable_set_alone_refuses_every_command_that_opens_the_database() {
    let dir = scratch();
    let config = dir.path().join("hub.toml");
    std::fs::write(
        &config,
        configuration(dir.path(), free_port(), &postgres("")),
    )
    .unwrap();
    for variable in PG_VARIABLES {
        let value = format!("{SECRET}-{variable}");
        let all = refused(hub(&config, &["serve"], &[(variable, &value)]));
        assert!(
            all.contains(&format!("variable {variable} is set")),
            "{variable}: {all}"
        );
        assert!(all.contains("storage.database_unsupported"), "{all}");
        assert!(!all.contains(SECRET), "{variable}: {all}");
    }
    // Every command that opens the database, not only `serve`.
    let backup = dir.path().join("backup");
    let backup = backup.to_str().unwrap();
    let to = config.to_str().unwrap();
    for args in [
        &["check"][..],
        &["init-admin"],
        &["backup", backup],
        &["rotate-keys"],
        &["db", "copy", "--to", to],
    ] {
        let all = refused(hub(&config, args, &[("PGPASSWORD", SECRET)]));
        assert!(
            all.contains("variable PGPASSWORD is set"),
            "{args:?}: {all}"
        );
        assert!(!all.contains(SECRET), "{args:?}: {all}");
    }
    // Nothing was made in the data directory: no SQLite in its place.
    assert!(!dir.path().join("data/hub.db").exists());
    // With none set, the start passes the checks and is refused because
    // nothing answers at the database's address (5.1-C2: before it, this
    // release could not use PostgreSQL); it never falls back to SQLite.
    let all = refused(hub(&config, &["serve"], &[]));
    assert!(all.contains("storage.database_unavailable"), "{all}");
    assert!(!dir.path().join("data/hub.db").exists());
}

#[test]
fn a_password_file_others_can_read_and_a_password_in_the_file_are_refused_by_their_key() {
    let dir = scratch();
    let config = dir.path().join("hub.toml");
    let port = free_port();
    let file = dir.path().join("database.password");
    std::fs::write(&file, format!("{SECRET}\n")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    let link = dir.path().join("link.password");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    for named in [&file, &link] {
        std::fs::write(
            &config,
            configuration(
                dir.path(),
                port,
                &postgres(&format!("password_file = \"{}\"\n", named.display())),
            ),
        )
        .unwrap();
        for command in ["serve", "check"] {
            let all = refused(hub(&config, &[command], &[]));
            assert!(all.contains("database.password_file"), "{all}");
            assert!(all.contains("chmod 600"), "{all}");
            assert!(!all.contains(SECRET), "{all}");
        }
    }
    // Only its owner may read it: the start goes on past the file, to
    // the connection, which nothing answers.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let all = refused(hub(&config, &["serve"], &[]));
    assert!(all.contains("storage.database_unavailable"), "{all}");
    assert!(!all.contains(SECRET), "{all}");
    // A password in the configuration itself.
    std::fs::write(
        &config,
        configuration(
            dir.path(),
            port,
            &postgres(&format!("password = \"{SECRET}\"\n")),
        ),
    )
    .unwrap();
    for command in ["serve", "check"] {
        let all = refused(hub(&config, &[command], &[]));
        assert!(all.contains("database.password"), "{all}");
        assert!(!all.contains(SECRET), "{all}");
    }
}

/// `openseat-hub serve` in the background, its output in `log`.
fn serve(config: &Path, log: &Path, variables: &[(&str, &str)]) -> Child {
    let out = std::fs::File::create(log).unwrap();
    hub(config, &["serve"], variables)
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap()
}

#[test]
fn without_the_table_the_hub_starts_on_sqlite_in_its_data_directory_and_is_healthy_on_any_host() {
    let dir = scratch();
    let config = dir.path().join("hub.toml");
    let log = dir.path().join("hub.log");
    let port = free_port();
    std::fs::write(&config, configuration(dir.path(), port, "")).unwrap();
    // A PG* variable means nothing to a Hub on SQLite: it starts as before.
    let mut child = serve(&config, &log, &[("PGPASSWORD", SECRET)]);
    let hub_host = format!("localhost:{port}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
            && http(port, "GET", &hub_host, "/api/v1/meta", &[], None).status == 200
        {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "the Hub ended at start ({status}): {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
        assert!(Instant::now() < deadline, "the Hub did not answer");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(dir.path().join("data/hub.db").is_file());

    for host in [
        hub_host.as_str(),
        &format!("127.0.0.1:{port}"),
        &format!("sales.apps.test:{port}"),
        "balancer.internal",
    ] {
        for (path, text) in [
            ("/.openseat-hub/live", "live\n"),
            ("/.openseat-hub/ready", "ready\n"),
        ] {
            let reply = http(port, "GET", host, path, &[], None);
            assert_eq!(reply.status, 200, "{host}{path}: {}", reply.text());
            assert_eq!(reply.text(), text, "{host}{path}");
            assert_eq!(reply.header("cache-control"), Some("no-store"));
            // No version, no session, no cookie.
            assert!(reply.set_cookies().is_empty(), "{host}{path}");
            let head = format!("{:?}", reply.headers).to_lowercase();
            assert!(!head.contains(openseat_types::VERSION), "{head}");
            // A query changes nothing.
            let reply = http(port, "GET", host, &format!("{path}?x=1"), &[], None);
            assert_eq!(reply.text(), text, "{host}{path}?x=1");
        }
        let reply = http(port, "POST", host, "/.openseat-hub/live", &[], Some(b""));
        assert_eq!(reply.status, 405, "{host}");
    }
    // An address next to them is not one of them.
    let reply = http(
        port,
        "GET",
        "balancer.internal",
        "/.openseat-hub/other",
        &[],
        None,
    );
    assert_eq!(reply.status, 421);

    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let _ = child.wait();
    let output = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!output.contains(".openseat-hub/"), "{output}");
    assert!(!output.contains(SECRET), "{output}");
}

/// Stage 6, C33 (e): a Hub on SQLite in a pod of a cluster whose pod and
/// volume it cannot know (the cluster's variable without the chart's
/// variables of the pod) refuses to start, unless the configuration
/// accepts the risk; it then starts and warns. The rule is part of the
/// start itself.
#[test]
fn a_hub_on_sqlite_in_a_cluster_without_its_pod_refuses_unless_the_risk_is_accepted() {
    let dir = scratch();
    let config = dir.path().join("hub.toml");
    let log = dir.path().join("hub.log");
    let port = free_port();
    let cluster = [
        ("KUBERNETES_SERVICE_HOST", "127.0.0.1"),
        ("KUBERNETES_SERVICE_PORT", "1"),
    ];
    std::fs::write(&config, configuration(dir.path(), port, "")).unwrap();
    let all = refused(hub(&config, &["serve"], &cluster));
    assert!(all.contains("storage.database_unsupported"), "{all}");
    assert!(all.contains("KUBERNETES_SERVICE_HOST"), "{all}");
    assert!(
        all.contains("kubernetes.accept_shared_volume_risk = true"),
        "{all}"
    );
    // The service account's token alone is the same mark.
    let token = dir.path().join("token");
    std::fs::write(&token, "not a token").unwrap();
    let all = refused(hub(
        &config,
        &["serve"],
        &[(
            "OPENSEAT_TEST_SERVICE_ACCOUNT_TOKEN",
            token.to_str().unwrap(),
        )],
    ));
    assert!(all.contains("storage.database_unsupported"), "{all}");
    assert!(all.contains("the service account's token"), "{all}");
    std::fs::write(
        &config,
        configuration(
            dir.path(),
            port,
            "[kubernetes]\naccept_shared_volume_risk = true\n",
        ),
    )
    .unwrap();
    let mut child = serve(&config, &log, &cluster);
    let hub_host = format!("localhost:{port}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
            && http(port, "GET", &hub_host, "/api/v1/meta", &[], None).status == 200
        {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "the Hub ended at start ({status}): {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
        assert!(Instant::now() < deadline, "the Hub did not answer");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let _ = child.wait();
    let output = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        output.contains("accept_shared_volume_risk = true` accepts that two Hub pods"),
        "{output}"
    );
}

/// Stage 6, C89: a Hub outside the cluster (a `kubernetes` entry with
/// `api_server`) is no pod, so the one-pod rule of its SQLite file (C33
/// (e), C81) does not apply: with the variables of a pod and of a cluster
/// in its environment, and without the risk accepted, it starts.
#[test]
fn a_hub_outside_the_cluster_on_sqlite_starts_whatever_pod_variables_it_has() {
    let dir = scratch();
    let config = dir.path().join("hub.toml");
    let log = dir.path().join("hub.log");
    let port = free_port();
    let keys = dir.path().join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::write(keys.join("kubernetes-ca.crt"), "not read at the start").unwrap();
    let token = keys.join("kubernetes-token");
    std::fs::write(&token, "token-one\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let account_token = dir.path().join("account-token");
    std::fs::write(&account_token, "not a token").unwrap();
    // An API that refuses the connection at once. The start asks the API one
    // request after another and waits out each (30 s, or 10 s for a change)
    // before the Hub answers, so with an address whose packets are dropped
    // it takes minutes, which is not what this test is about.
    std::fs::write(
        &config,
        format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
             namespace = \"content\"\nvolume_claim = \"data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{1}\"\n\
             architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n\
             api_server = \"https://127.0.0.1:1\"\n\
             api_ca_file = \"kubernetes-ca.crt\"\napi_token_file = \"kubernetes-token\"\nagent_route = \"direct\"\n\
             [[images]]\nname = \"py\"\nreference = \"registry.example.com/py@sha256:{2}\"\n",
            dir.path().display(),
            "0".repeat(64),
            "1".repeat(64)
        ),
    )
    .unwrap();
    let pod = [
        ("KUBERNETES_SERVICE_HOST", "127.0.0.1"),
        ("KUBERNETES_SERVICE_PORT", "1"),
        ("OPENSEAT_POD_NAMESPACE", "openseat"),
        ("OPENSEAT_POD_NAME", "openseat-hub-0"),
        ("OPENSEAT_POD_UID", "0b8a3c1e-4b5f-4f43-9d2f-7f7e2a1c9b10"),
        (
            "OPENSEAT_TEST_SERVICE_ACCOUNT_TOKEN",
            account_token.to_str().unwrap(),
        ),
    ];
    let mut child = serve(&config, &log, &pod);
    let hub_host = format!("localhost:{port}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
            && http(port, "GET", &hub_host, "/api/v1/meta", &[], None).status == 200
        {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "the Hub ended at start ({status}): {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
        assert!(
            Instant::now() < deadline,
            "the Hub did not answer: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let _ = child.wait();
    let output = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!output.contains("storage.database_unsupported"), "{output}");
    assert!(!output.contains("accept_shared_volume_risk"), "{output}");
}

/// The answers need no database: with the store closed, `/live` and
/// `/ready` answer as before, until the last ping is older than
/// `access.max_stale`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_health_addresses_send_no_statement_to_the_database() {
    let dir = scratch();
    let config =
        openseat_types::config::HubConfig::parse(&configuration(dir.path(), free_port(), ""))
            .unwrap();
    let app = startup::build(config, None).await.unwrap();
    let server = startup::server(&app);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(listener::serve(
        Arc::clone(&server),
        tcp,
        None,
        stopping,
        Duration::from_secs(5),
    ));
    let get = |path: &'static str| {
        tokio::task::spawn_blocking(move || http(port, "GET", "elsewhere.example", path, &[], None))
    };
    assert!(server.health.is_ready());
    app.store.close().await;
    for _ in 0..3 {
        assert_eq!(get("/.openseat-hub/live").await.unwrap().status, 200);
        assert_eq!(get("/.openseat-hub/ready").await.unwrap().status, 200);
    }
    let _ = stop.send(true);
    let _ = serving.await;
}

/// `/ready` follows the background ping: ready while the last success is
/// at most `access.max_stale` old.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_follows_the_last_successful_ping() {
    let answers = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let pinged = Arc::clone(&answers);
    let health = listener::Health::start(
        move || {
            let answer = pinged.load(std::sync::atomic::Ordering::SeqCst);
            async move { answer }
        },
        Duration::from_secs(3),
    );
    assert!(
        health.is_ready(),
        "ready at once: the store answered at start"
    );
    answers.store(false, std::sync::atomic::Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    while health.is_ready() {
        assert!(Instant::now() < deadline, "still ready without pings");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    answers.store(true, std::sync::atomic::Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !health.is_ready() {
        assert!(Instant::now() < deadline, "not ready again after pings");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
