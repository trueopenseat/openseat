//! A space on one node (stage 5.2, piece 5.2c3): the holder, the
//! answer of a node that is not the holder, a deployment sent to a node
//! that is not, a space changed to one node, and the confirmation that a
//! second node waits for (C75, C98, C102, C110).
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`. They need a
//! build with the feature `cluster-preview`, as a build without it
//! admits one member (C90), the database of the harness, and Python at
//! `/usr/local/bin/python3`. Without them each test writes one line and
//! passes.

#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const SPACE: &str = "single";
const BALANCER_COOKIE: &str = "SERVERID";

/// A node silent for 25 s may be declared gone.
fn cluster_section(cookie: &str) -> String {
    format!(
        "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\nbalancer_cookie = \"{cookie}\"\n"
    )
}

/// The document type of the tests of published outputs: its run writes a
/// page with a script of the bundle.
const OUTPUT_TYPE: &str = include_str!("../../../tests/fixtures/output-type/output-script.star");

const TYPE: &str = r#"content_type(
    name = "plainsocket", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "request",
)

def detect(bundle):
    if bundle.has("serve.py"):
        return match(reason = "serve.py is there")
    return None

def plan(ctx):
    return service_plan(
        environment = python_uv(lockfile = "uv.lock", python = None),
        launch = launch(
            command = ["{env}/bin/python", "{bundle}/serve.py", "{socket}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200], interval = "500ms"),
        routing = routing(websocket = False),
        defaults = capacity(slots_per_instance = 4),
    )
"#;

/// The project of the service: no dependency, so the lock needs no
/// index (a service plan must have an environment).
const PYPROJECT: &str = "[project]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                         requires-python = \">=3.9\"\ndependencies = []\n";

const LOCK: &str = "version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n\n\
                    [[package]]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                    source = { virtual = \".\" }\n";

const SERVER: &str = r#"import http.server, os, socketserver, sys, time

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(0.5)
        here = os.path.dirname(os.path.abspath(__file__))
        with open(os.path.join(here, "version.txt")) as marker:
            version = marker.read().strip()
        body = (version + " " + os.environ.get("API_KEY", "-")).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass

class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

Server(sys.argv[1], Handler).serve_forever()
"#;

/// `nodes` nodes with the `[cluster]` times and the cookie's name, and a
/// directory of content types; none is started. `None` where the test
/// cannot run.
fn cluster_of(test: &str, nodes: usize) -> Option<(Cluster, tempfile::TempDir)> {
    cluster_with(test, nodes, false)
}

/// [`cluster_of`], with the harness's balancer in front of the nodes
/// when `balancer`; the nodes then name the balancer's own cookie.
fn cluster_with(test: &str, nodes: usize, balancer: bool) -> Option<(Cluster, tempfile::TempDir)> {
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return None;
    }
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return None;
    }
    if !std::path::Path::new("/usr/local/bin/python3").exists() {
        eprintln!("skipped: {test}: no Python at /usr/local/bin/python3");
        return None;
    }
    let own = NodeOptions {
        pid_namespace: false,
        runtime_dir: RuntimeDir::Own,
    };
    let cluster = Cluster::start(ClusterOptions {
        nodes,
        balancer,
        start: StartNodes::None,
        node_options: (0..nodes)
            .map(|index| (index, own))
            .collect::<BTreeMap<_, _>>(),
        ..ClusterOptions::default()
    });
    let types = types_dir::new();
    std::fs::set_permissions(
        types.path(),
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(types.path().join("plainsocket.star"), TYPE).unwrap();
    std::fs::write(types.path().join("output-script.star"), OUTPUT_TYPE).unwrap();
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(
            node.config_path(),
            format!(
                "{config}{}\n[content_types]\ndir = \"{}\"\n",
                cluster_section(if balancer {
                    cluster::balancer::COOKIE
                } else {
                    BALANCER_COOKIE
                }),
                types.path().display()
            ),
        )
        .unwrap();
    }
    Some((cluster, types))
}

/// Three nodes, all started and confirmed.
fn three_nodes(test: &str) -> Option<(Cluster, String, tempfile::TempDir)> {
    let (cluster, types) = cluster_of(test, 3)?;
    let token = cluster.first_admin(0);
    for index in 1..3 {
        cluster.node(index).start();
    }
    Some((cluster, token, types))
}

fn eventually(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn project_of(cluster: &Cluster, name: &str) -> PathBuf {
    cluster.dir().join("projects").join(name)
}

/// The service, deployed through the first node, with `capacity.nodes`
/// as given.
fn deploy(cluster: &Cluster, min: u32, max: u32, nodes: &str) {
    deploy_as(cluster, SPACE, min, max, nodes);
}

/// [`deploy`] of the space `name`.
fn deploy_as(cluster: &Cluster, name: &str, min: u32, max: u32, nodes: &str) {
    let dir = project_of(cluster, name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("serve.py"), SERVER).unwrap();
    std::fs::write(dir.join("version.txt"), "one").unwrap();
    std::fs::write(dir.join("pyproject.toml"), PYPROJECT).unwrap();
    std::fs::write(dir.join("uv.lock"), LOCK).unwrap();
    // An empty `nodes` leaves the setting out.
    let nodes = if nodes.is_empty() {
        String::new()
    } else {
        format!("nodes = \"{nodes}\"\n")
    };
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n[space]\nname = \"{name}\"\ntype = \"plainsocket\"\n\n\
             [capacity]\nmin_instances = {min}\nmax_instances = {max}\n{nodes}"
        ),
    )
    .unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

/// The members that hold entries of the space, by name.
fn owners(cluster: &Cluster) -> Vec<String> {
    cluster
        .database()
        .sql(&format!(
            "SELECT DISTINCT n.name AS node FROM placement_entries e \
             JOIN nodes n ON n.id = e.owner_id AND n.ended_at IS NULL \
             JOIN spaces s ON s.id = e.space_id \
             WHERE s.name = '{SPACE}' AND e.count > 0 ORDER BY n.name"
        ))
        .into_iter()
        .map(|row| row["node"].as_str().unwrap().to_owned())
        .collect()
}

/// The name of the member that holds the space, if one does.
fn holder(cluster: &Cluster) -> Option<String> {
    cluster
        .database()
        .sql(&format!(
            "SELECT n.name AS node FROM space_placement p \
             JOIN spaces s ON s.id = p.space_id \
             JOIN nodes n ON n.id = p.holder WHERE s.name = '{SPACE}'"
        ))
        .first()
        .and_then(|row| row["node"].as_str().map(str::to_owned))
}

/// A request for the space to `node`, as a browser (`page`) or not.
fn ask(node: &cluster::Node, token: &str, page: bool, cookie: Option<&str>) -> common::Reply {
    let bearer = format!("Bearer {token}");
    let mut headers = vec![("Authorization", bearer.as_str())];
    if page {
        headers.push((
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        ));
    }
    if let Some(cookie) = cookie {
        headers.push(("Cookie", cookie));
    }
    common::http(
        node.port(),
        "GET",
        &node.space_host(SPACE),
        "/",
        &headers,
        None,
    )
}

/// Visitors at the nodes until [`Load::stop`].
struct Load {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Load {
    fn start(cluster: &Cluster, token: &str, each: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for node in cluster.nodes() {
            let (port, host) = (node.port(), node.space_host(SPACE));
            let bearer = format!("Bearer {token}");
            for _ in 0..each {
                let (stop, host, bearer) = (Arc::clone(&stop), host.clone(), bearer.clone());
                threads.push(std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let _ = common::http(
                            port,
                            "GET",
                            &host,
                            "/",
                            &[("Authorization", bearer.as_str())],
                            None,
                        );
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }));
            }
        }
        Self { stop, threads }
    }

    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

/// [C75] A space on one node with visitors at three nodes holds entries
/// of one member only, sampled all the while; the member is the holder.
/// A node that is not the holder sends a browser to it with the
/// balancer's cookie, refuses a request that is not a page with the
/// holder's name, and does not send a browser twice (C98, C110).
#[test]
fn a_space_on_one_node_holds_entries_of_one_member_and_the_others_say_where() {
    let Some((cluster, token, _types)) = three_nodes("a_space_on_one_node_holds_entries") else {
        return;
    };
    deploy(&cluster, 1, 4, "one");
    let load = Load::start(&cluster, &token, 3);
    let started = Instant::now();
    let mut seen_entries = false;
    while started.elapsed() < Duration::from_secs(45) {
        let owners = owners(&cluster);
        assert!(owners.len() <= 1, "entries of several members: {owners:?}");
        seen_entries |= !owners.is_empty();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(seen_entries, "the space never held an entry");
    let held = holder(&cluster).expect("the space has a holder");
    assert_eq!(owners(&cluster), vec![held.clone()]);
    load.stop();

    let other = cluster
        .nodes()
        .iter()
        .find(|node| node.name() != held)
        .expect("a node that is not the holder");
    // A browser's page: sent to the holder, by the cookie the balancer
    // routes by, at the space's own address.
    let page = ask(other, &token, true, None);
    assert_eq!(page.status, 307, "{}", page.text());
    let location = page.header("location").expect("a location").to_owned();
    assert_eq!(location, format!("http://{}/", other.space_host(SPACE)));
    let cookies: Vec<String> = page
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, value)| value.clone())
        .collect();
    assert!(
        cookies.contains(&format!(
            "{BALANCER_COOKIE}={held}; Path=/; HttpOnly; SameSite=Lax"
        )),
        "{cookies:?}"
    );
    // The same arrival with the Hub's short cookie: a second arrival at
    // a node that does not hold the space is refused, not sent again.
    let again = ask(other, &token, true, Some("openseat_elsewhere=1"));
    assert_eq!(again.status, 503, "{}", again.text());
    assert!(
        again.text().contains("held by the node"),
        "{}",
        again.text()
    );
    assert_eq!(again.header("x-openseat-held-by"), Some(held.as_str()));
    // A request that is not a page: `503` with the holder's name.
    let api = ask(other, &token, false, None);
    assert_eq!(api.status, 503, "{}", api.text());
    assert_eq!(api.header("x-openseat-held-by"), Some(held.as_str()));
    // The holder serves.
    let holder_node = cluster
        .nodes()
        .iter()
        .find(|node| node.name() == held)
        .unwrap();
    eventually("the holder to answer", Duration::from_secs(60), || {
        ask(holder_node, &token, false, None).status == 200
    });
}

/// [C102, C124(6)] A deployment sent to a node that does not hold the
/// space is built there; its run is the holder's, which runs it, and the
/// deployment succeeds.
#[test]
fn a_deployment_sent_to_a_node_that_is_not_the_holder_is_run_by_the_holder() {
    let Some((cluster, _token, _types)) = three_nodes("a_deployment_sent_to_a_node") else {
        return;
    };
    let dir = cluster.dir().join("projects").join("doc");
    std::fs::create_dir_all(&dir).unwrap();
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/output-script");
    for file in ["build.sh", "notes.txt"] {
        std::fs::copy(fixtures.join(file), dir.join(file)).unwrap();
    }
    std::fs::create_dir_all(dir.join("extra")).unwrap();
    std::fs::copy(
        fixtures.join("extra").join("index.html"),
        dir.join("extra").join("index.html"),
    )
    .unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n\n[space]\nname = \"doc\"\ntype = \"output-script\"\n\n\
         [capacity]\nnodes = \"one\"\n",
    )
    .unwrap();
    // The first deployment, through the first node, makes it the holder.
    let first = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(first.code, 0, "{}", first.all());
    let rows = |cluster: &Cluster| {
        cluster.database().sql(
            "SELECT r.node_id AS runner, p.holder AS holder, r.state AS state \
             FROM runs r JOIN spaces s ON s.id = r.space_id \
             JOIN space_placement p ON p.space_id = s.id \
             WHERE s.name = 'doc' AND r.trigger = 'deploy' ORDER BY r.id",
        )
    };
    let rows_now = rows(&cluster);
    assert_eq!(rows_now.len(), 1, "{rows_now:?}");
    assert_eq!(rows_now[0]["runner"], rows_now[0]["holder"], "{rows_now:?}");
    // The second, through the last node, which is not the holder.
    let last = cluster.node(2);
    let again = cluster.login(
        &last.url(),
        "admin2",
        "admin",
        common::ADMIN_PASSWORD,
        None,
        true,
    );
    again.ok();
    std::fs::write(dir.join("notes.txt"), "second deployment\n").unwrap();
    let second = cluster.cli("admin2", Some(&dir), &["deploy"], None);
    assert_eq!(second.code, 0, "{}", second.all());
    let rows_now = rows(&cluster);
    assert_eq!(rows_now.len(), 2, "{rows_now:?}");
    for row in &rows_now {
        assert_eq!(row["runner"], row["holder"], "{rows_now:?}");
        assert_eq!(row["state"], "succeeded", "{rows_now:?}");
    }

    // A rollback through the same node, to the first version, whose
    // output is no longer there: the run that renders it is queued with
    // the version stored (a rollback's target always is), and still only
    // the holder takes it; the node that asked ends its wait by the row.
    let ids = cluster.database().sql(
        "SELECT r.id AS run, s.id AS space FROM runs r JOIN spaces s ON s.id = r.space_id \
         WHERE s.name = 'doc' AND r.trigger = 'deploy' ORDER BY r.id",
    );
    let (run, space) = (
        ids[0]["run"].as_str().unwrap().to_owned(),
        ids[0]["space"].as_str().unwrap().to_owned(),
    );
    let output = cluster.data_dir().join("outputs").join(&space).join(&run);
    assert!(output.is_dir(), "the first output is kept: {output:?}");
    let status = std::process::Command::new("chmod")
        .arg("-R")
        .arg("u+w")
        .arg(&output)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_dir_all(&output).unwrap();
    let back = cluster.cli("admin2", Some(&dir), &["rollback", "1"], None);
    assert_eq!(back.code, 0, "{}", back.all());
    let rolled = cluster.database().sql(
        "SELECT r.node_id AS runner, p.holder AS holder, r.state AS state \
         FROM runs r JOIN spaces s ON s.id = r.space_id \
         JOIN space_placement p ON p.space_id = s.id \
         WHERE s.name = 'doc' AND r.trigger = 'rollback'",
    );
    assert_eq!(rolled.len(), 1, "{rolled:?}");
    assert_eq!(rolled[0]["runner"], rolled[0]["holder"], "{rolled:?}");
    assert_eq!(rolled[0]["state"], "succeeded", "{rolled:?}");
}

/// [C98, C112(7)] The second node of an installation stays `joining` until
/// an administrator has confirmed once. `openseat admin nodes confirm`
/// lists the spaces that have data and no explicit `capacity.nodes` and
/// changes nothing; with `--yes` it records the confirmation. A third node
/// is not asked again.
#[test]
fn a_second_node_waits_for_the_confirmation_and_a_third_is_not_asked_again() {
    let Some((cluster, _types)) = cluster_of("a_second_node_waits_for_the_confirmation", 3) else {
        return;
    };
    cluster.first_admin_unconfirmed(0);
    cluster.node(1).launch();
    let state_of = |name: &str| -> Option<String> {
        cluster
            .database()
            .sql(&format!(
                "SELECT state FROM nodes WHERE name = '{name}' AND ended_at IS NULL"
            ))
            .first()
            .and_then(|row| row["state"].as_str().map(str::to_owned))
    };
    let second = cluster.node(1).name().to_owned();
    eventually("the second node to join", Duration::from_secs(120), || {
        state_of(&second).is_some()
    });
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(state_of(&second).as_deref(), Some("joining"));
    eventually(
        "the second node to say it waits for the confirmation",
        Duration::from_secs(60),
        || {
            cluster.node(1).log().contains("node.unconfirmed")
                || cluster.node(1).log().contains("confirm")
        },
    );
    // A space that has data and sets no `capacity.nodes`: the list names
    // it.
    deploy_as(&cluster, "legacy", 0, 1, "");
    let id = cluster
        .database()
        .sql("SELECT id FROM spaces WHERE name = 'legacy'");
    let data = cluster
        .data_dir()
        .join("spaces")
        .join(id[0]["id"].as_str().unwrap())
        .join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("keep.db"), "data\n").unwrap();
    // Without `--yes` nothing is changed.
    let listed = cluster.cli("admin", None, &["admin", "nodes", "confirm"], None);
    assert_eq!(listed.code, 0, "{}", listed.all());
    assert!(
        listed
            .stdout
            .contains("These spaces have data and set no `capacity.nodes`."),
        "{}",
        listed.all()
    );
    assert!(listed.stdout.contains("legacy"), "{}", listed.all());
    assert!(
        listed.stdout.contains("Nothing was changed."),
        "{}",
        listed.all()
    );
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(state_of(&second).as_deref(), Some("joining"));
    // With `--yes` it is recorded, and the node becomes active.
    let confirmed = cluster.cli("admin", None, &["admin", "nodes", "confirm", "--yes"], None);
    assert_eq!(confirmed.code, 0, "{}", confirmed.all());
    eventually(
        "the second node to become active",
        Duration::from_secs(60),
        || state_of(&second).as_deref() == Some("active"),
    );
    // A third node is not asked again.
    cluster.node(2).start();
    let third = cluster.node(2).name().to_owned();
    eventually(
        "the third node to become active",
        Duration::from_secs(60),
        || state_of(&third).as_deref() == Some("active"),
    );
    let again = cluster.cli("admin", None, &["admin", "nodes", "confirm"], None);
    assert!(
        again.stdout.contains("nothing is asked again."),
        "{}",
        again.all()
    );
    assert!(
        again.stdout.contains("Already confirmed ("),
        "{}",
        again.all()
    );
}

/// One request of a browser through the balancer: a page of `host`.
fn page_through(
    browser: &mut cluster::balancer::Browser,
    token: &str,
    path: &str,
) -> common::Reply {
    let bearer = format!("Bearer {token}");
    browser.request(
        "GET",
        path,
        &[
            ("Authorization", bearer.as_str()),
            (
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
        ],
        None,
    )
}

/// The address of the space `name` as a browser names it at the
/// balancer.
fn at_balancer(cluster: &Cluster, name: &str) -> String {
    let own = cluster.node(0).space_host(name);
    let (host, _) = own.rsplit_once(':').unwrap();
    format!("{host}:{}", cluster.balancer().port())
}

/// [C75, C110, acceptance] Behind the harness's balancer, thirty browsers
/// of a space on one node reach the holder by their second request and
/// stay with it; their requests for a space on any node go on being
/// answered; and a balancer that ignores its cookie gets the answer
/// `503` at the second arrival at a node that does not hold the space,
/// never a third redirect.
#[test]
fn thirty_browsers_reach_the_holder_by_their_second_request_and_stay() {
    let Some((cluster, _types)) = cluster_with("thirty_browsers_reach_the_holder", 3, true) else {
        return;
    };
    let token = cluster.first_admin(0);
    for index in 1..3 {
        cluster.node(index).start();
    }
    deploy(&cluster, 1, 4, "one");
    deploy_as(&cluster, "roam", 1, 4, "any");
    eventually(
        "the space to have a holder",
        Duration::from_secs(90),
        || holder(&cluster).is_some(),
    );
    let held = holder(&cluster).unwrap();
    let held_index = cluster
        .nodes()
        .iter()
        .position(|node| node.name() == held)
        .unwrap();
    eventually("the holder to answer", Duration::from_secs(90), || {
        ask(cluster.node(held_index), &token, false, None).status == 200
    });
    let balancer = cluster.balancer();
    balancer.wait_for("every node in", Duration::from_secs(30), |view| {
        (0..3).all(|node| view.standing(node) == cluster::balancer::Standing::In)
    });
    let host = at_balancer(&cluster, SPACE);
    let roam = at_balancer(&cluster, "roam");

    // Every node knows the space (a node builds the specification of a
    // space it has not heard of within the poll of the nodes), and then
    // none has been asked for a while: the first page of each browser is
    // at a node with no answer of its claim to go by.
    eventually(
        "every node to know the space",
        Duration::from_secs(150),
        || {
            (0..3).all(|node| {
                let status = ask(cluster.node(node), &token, true, None).status;
                status == 200 || status == 307
            })
        },
    );
    std::thread::sleep(Duration::from_secs(3));
    // No visitors are kept at the nodes: a node that has not been asked
    // for the space holds the first page for the claim's answer (C158(2)),
    // and the browser is sent on at once.
    let mut browsers: Vec<_> = (0..30).map(|_| balancer.browser_at(&host)).collect();
    let mut sent_on = 0;
    for (number, browser) in browsers.iter_mut().enumerate() {
        // The first request may be at a node that does not hold the
        // space: it is sent on, once, with the balancer's cookie. The
        // holder is reached by the second request at the latest, and the
        // browser is never sent on twice in a row.
        let began = Instant::now();
        let mut statuses = vec![page_through(browser, &token, "/")];
        let first_took = began.elapsed();
        if statuses[0].status == 307 {
            sent_on += 1;
            statuses.push(page_through(browser, &token, "/"));
        }
        let seen: Vec<u16> = statuses.iter().map(|reply| reply.status).collect();
        if statuses.last().unwrap().status != 200 {
            let direct: Vec<u16> = (0..3)
                .map(|node| ask(cluster.node(node), &token, true, None).status)
                .collect();
            panic!(
                "browser {number} did not reach the holder by its second request: {seen:?} \
                 (the first took {first_took:?}; the holder is node {held_index}; a page at \
                 each node now: {direct:?}) {}",
                statuses.last().unwrap().text()
            );
        }
        assert_eq!(
            statuses.last().unwrap().status,
            200,
            "browser {number} did not reach the holder by its second request: {seen:?} (the first took {first_took:?}) {}",
            statuses.last().unwrap().text()
        );
        assert_eq!(
            balancer.node_of(browser),
            Some(held_index),
            "browser {number}"
        );
        // It stays: five more requests, each answered by the holder.
        for _ in 0..5 {
            let again = page_through(browser, &token, "/");
            assert_eq!(again.status, 200, "browser {number}: {}", again.text());
            assert_eq!(balancer.node_of(browser), Some(held_index));
        }
    }
    // The same browsers' sessions with another space go on, at the node
    // that space's cookie names, whatever it is. A node that has no
    // instance of it yet starts one, and says so meanwhile.
    for (number, browser) in browsers.iter_mut().enumerate() {
        browser.go_to(&roam);
        let started = Instant::now();
        while page_through(browser, &token, "/").status != 200 {
            assert!(
                started.elapsed() < Duration::from_secs(90),
                "browser {number} at roam: no answer"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        for _ in 0..3 {
            let there = page_through(browser, &token, "/");
            assert_eq!(
                there.status,
                200,
                "browser {number} at roam: {}",
                there.text()
            );
        }
        // And back: the first space's cookie was kept for its host.
        browser.go_to(&host);
        let back = page_through(browser, &token, "/");
        assert_eq!(back.status, 200, "browser {number}: {}", back.text());
        assert_eq!(balancer.node_of(browser), Some(held_index));
    }
    assert!(
        sent_on > 0,
        "no browser began at a node that is not the holder"
    );
    assert_eq!(owners(&cluster), vec![held.clone()]);

    // A burst: after another pause with no visitors, ten browsers arrive
    // at once. The same holds for each: the holder by the second request
    // at the latest, never sent on twice in a row, and it stays.
    std::thread::sleep(Duration::from_secs(3));
    let burst: Vec<_> = (0..10).map(|_| balancer.browser_at(&host)).collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = burst
            .into_iter()
            .enumerate()
            .map(|(number, mut browser)| {
                let (balancer, token) = (&balancer, &token);
                scope.spawn(move || {
                    // Ten at once exceed what the holder's instance takes
                    // at once, and it answers "starting" for the ones
                    // beyond (not a matter of where they went): what is
                    // asked is that each is at the holder by its second
                    // request, and then served.
                    let mut statuses = vec![page_through(&mut browser, token, "/")];
                    if statuses[0].status == 307 {
                        statuses.push(page_through(&mut browser, token, "/"));
                    }
                    let seen: Vec<u16> = statuses.iter().map(|reply| reply.status).collect();
                    assert_ne!(
                        statuses.last().unwrap().status,
                        307,
                        "burst browser {number} was sent on twice in a row: {seen:?}"
                    );
                    assert_eq!(
                        balancer.node_of(&browser),
                        Some(held_index),
                        "burst browser {number} did not reach the holder by its second request: {seen:?} {}",
                        statuses.last().unwrap().text()
                    );
                    let began = Instant::now();
                    loop {
                        let reply = page_through(&mut browser, token, "/");
                        if reply.status == 200 {
                            break;
                        }
                        // Each try while the holder starts is at the holder
                        // and is not sent on.
                        assert_ne!(
                            reply.status, 307,
                            "burst browser {number} was sent on while it waited for the holder: {}",
                            reply.text()
                        );
                        assert_eq!(
                            balancer.node_of(&browser),
                            Some(held_index),
                            "burst browser {number} left the holder while it waited: {} {}",
                            reply.status,
                            reply.text()
                        );
                        assert!(
                            began.elapsed() < Duration::from_secs(60),
                            "burst browser {number}: no answer from the holder"
                        );
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    for _ in 0..5 {
                        let again = page_through(&mut browser, token, "/");
                        assert_eq!(again.status, 200, "burst browser {number}: {}", again.text());
                        assert_eq!(balancer.node_of(&browser), Some(held_index));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
    assert_eq!(owners(&cluster), vec![held.clone()]);

    // A balancer that ignores its cookie: a browser sent on is sent to
    // the next node, and a second arrival at a node that is not the
    // holder is answered `503`, not sent on again.
    balancer.ignore_the_cookie(true);
    let mut refused = 0;
    for number in 0..12 {
        let mut browser = balancer.browser_at(&host);
        let mut statuses = Vec::new();
        for _ in 0..4 {
            statuses.push(page_through(&mut browser, &token, "/").status);
        }
        for pair in statuses.windows(2) {
            assert!(
                !(pair[0] == 307 && pair[1] == 307),
                "browser {number} was sent on twice in a row: {statuses:?}"
            );
        }
        let sent_on_by = statuses.iter().filter(|status| **status == 307).count();
        let refused_by = statuses.iter().filter(|status| **status == 503).count();
        // Every arrival at a node that is not the holder is either the
        // first (sent on) or a later one (refused); the three nodes are
        // asked in turn, so a browser is sent on at most once.
        assert!(sent_on_by <= 1, "browser {number}: {statuses:?}");
        refused += refused_by;
    }
    assert!(refused > 0, "no browser was refused at a second arrival");
    balancer.ignore_the_cookie(false);
}
