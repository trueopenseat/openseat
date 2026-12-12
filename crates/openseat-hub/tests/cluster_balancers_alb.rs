//! The harness's balancer made to behave as an AWS Application Load
//! Balancer does, and spaces on any node behind it (stage 5.2, piece
//! 5.2e1; C161, C162).
//!
//! Two parts:
//!
//! *   the mode itself, with stand-in nodes: its own opaque cookie that a
//!     node cannot move, a `404` or a `503` from the health check that
//!     takes a node out and moves its sticky browsers, and the forwarded
//!     headers. These need nothing but this machine;
//! *   real nodes behind it: a space that runs on any node keeps each
//!     browser on its node, a node taken out moves its browsers, the Hub
//!     believes TLS from the balancer when `server.trusted_proxies` holds
//!     its range, and `openseat-hub check` warns of a space on one node.
//!     These need a build with the feature `cluster-preview`, the database
//!     of the harness, and Python at `/usr/local/bin/python3`. Without
//!     them each test writes one line and passes.

#[path = "common/balanced.rs"]
mod balanced;
#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use balanced::Front;
use cluster::balancer::{ALB_COOKIE, Balancer, BalancerOptions, StandIn, Standing};
use cluster::{Cluster, ClusterOptions, Freeze, Needs, StartNodes};
use std::collections::BTreeSet;
use std::time::Duration;

fn alb_stand_ins(count: usize) -> (Vec<StandIn>, Balancer) {
    let options = BalancerOptions::alb();
    let nodes: Vec<StandIn> = (0..count)
        .map(|i| StandIn::start_with(&format!("s{i}"), &options))
        .collect();
    let balancer = Balancer::start(nodes.iter().map(StandIn::backend).collect(), options);
    assert!(
        balancer.taken_out().is_empty(),
        "every stand-in answered the first check"
    );
    (nodes, balancer)
}

// ---------------------------------------------------------------------
// The mode, with stand-in nodes.

/// [C161(3), C162(2)] The browsers of an ALB-like balancer stay on their
/// nodes by a cookie of its own, `AWSALB`, whose value names no node; a
/// node that sets that cookie does not move a browser.
#[test]
fn the_alb_mode_keeps_browsers_by_a_cookie_of_its_own_that_a_node_cannot_move() {
    let (nodes, balancer) = alb_stand_ins(3);
    assert_eq!(balancer.cookie(), ALB_COOKIE);
    let mut used = BTreeSet::new();
    for number in 0..12 {
        let mut browser = balancer.browser();
        let first = browser.get("/who");
        assert_eq!(first.status, 200, "{}", first.text());
        let node = balancer
            .node_of(&browser)
            .expect("the answer sets a cookie");
        assert_eq!(first.text(), nodes[node].name());
        assert_eq!(first.header("x-harness-node"), Some(nodes[node].name()));
        used.insert(node);
        // The value is the balancer's: no node's name is in it.
        let value = browser.cookie(ALB_COOKIE).unwrap();
        assert!(
            nodes.iter().all(|n| !value.contains(n.name())) && value.len() >= 32,
            "browser {number}: {value}"
        );
        let cookie = first
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(cookie.contains("Max-Age="), "duration-based: {cookie}");
        for _ in 0..4 {
            assert_eq!(browser.get("/who").text(), nodes[node].name());
        }
        // A node that writes the balancer's cookie, as a Hub would to
        // move a browser, moves nothing to the node it names: the browser
        // holds a value the balancer never made, so for the balancer it
        // is a new one, and the balancer gives it a cookie of its own at
        // once.
        let other = nodes[(node + 1) % 3].name().to_owned();
        browser.get(&format!("/move/{other}"));
        let next = browser.get("/who");
        assert!(
            next.set_cookies()
                .iter()
                .any(|c| c.starts_with("AWSALB=") && !c.contains(&other)),
            "browser {number}: the balancer did not take the browser for a new one: {:?}",
            next.headers
        );
        let kept = balancer
            .node_of(&browser)
            .expect("the balancer's cookie is back");
        for _ in 0..3 {
            assert_eq!(
                browser.get("/who").text(),
                nodes[kept].name(),
                "browser {number}"
            );
        }
    }
    assert!(used.len() >= 2, "new browsers are spread: {used:?}");
    // A value the balancer never made, which names a node, steers nobody
    // to it: nine browsers with it are spread as new ones.
    let mut named = BTreeSet::new();
    for _ in 0..9 {
        let mut forged = balancer.browser();
        let reply = forged.request("GET", "/who", &[("Cookie", "AWSALB=s1")], None);
        assert_eq!(reply.status, 200);
        assert!(
            reply.set_cookies().iter().any(|c| c.starts_with("AWSALB=")),
            "{:?}",
            reply.headers
        );
        named.insert(reply.text());
    }
    assert!(
        named.len() >= 2,
        "a cookie that names a node steered the balancer: {named:?}"
    );
}

/// [C161(3), C80] A health check of an ALB takes a node out for a `404` as
/// for a `503`, and its sticky browsers go to another node; the plain
/// mode keeps them for a `404` (which is the meaning of C80 for the
/// balancers that can read it). A node that answers `200` again is in, and
/// the browsers that moved stay where they are.
#[test]
fn the_alb_mode_takes_a_node_out_for_a_404_or_a_503_and_moves_its_browsers() {
    for status in [503, 404] {
        let (nodes, balancer) = alb_stand_ins(3);
        let mut browsers: Vec<_> = (0..9).map(|_| balancer.browser()).collect();
        let mut at: Vec<usize> = Vec::new();
        for browser in &mut browsers {
            browser.get("/who");
            at.push(balancer.node_of(browser).unwrap());
        }
        let victim = at[0];
        nodes[victim].set_ready(status);
        balancer.wait_for(
            "the node to be taken out",
            Duration::from_secs(30),
            |view| view.standing(victim) == Standing::Out,
        );
        assert_eq!(balancer.taken_out(), vec![victim], "status {status}");
        assert!(
            balancer.kept().is_empty(),
            "status {status}: an ALB has no node that only keeps its browsers"
        );
        for (number, browser) in browsers.iter_mut().enumerate() {
            let reply = browser.get("/who");
            assert_eq!(reply.status, 200, "status {status}: {}", reply.text());
            let now = balancer.node_of(browser).unwrap();
            if at[number] == victim {
                assert_ne!(
                    now, victim,
                    "status {status}: browser {number} was not moved"
                );
            } else {
                assert_eq!(
                    now, at[number],
                    "status {status}: browser {number} was moved"
                );
            }
            assert_eq!(reply.text(), nodes[now].name());
        }
        let moved: Vec<usize> = (0..9)
            .map(|n| balancer.node_of(&browsers[n]).unwrap())
            .collect();
        // The node answers again: it is in, and nobody moves back.
        nodes[victim].set_ready(200);
        balancer.wait_for("the node to be in", Duration::from_secs(30), |view| {
            view.standing(victim) == Standing::In
        });
        for (number, browser) in browsers.iter_mut().enumerate() {
            browser.get("/who");
            assert_eq!(
                balancer.node_of(browser),
                Some(moved[number]),
                "status {status}: browser {number} moved back"
            );
        }
    }
}

/// [C161(3)] An ALB-like balancer sets the forwarded headers as ALB does:
/// the address it saw appended to what the browser sent, `https` for the
/// scheme of its listener and the port; a client's `X-Forwarded-Host` passes
/// on untouched and none is added.
#[test]
fn the_alb_mode_sets_the_forwarded_headers() {
    let (_nodes, balancer) = alb_stand_ins(1);
    let mut browser = balancer.browser();
    let reply = browser.request(
        "GET",
        "/head",
        &[
            ("X-Forwarded-For", "203.0.113.9"),
            ("x-forwarded-proto", "http"),
            ("X-Forwarded-Host", "elsewhere.example"),
            ("Forwarded", "for=203.0.113.9"),
        ],
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let head = reply.text();
    let values = |name: &str| -> Vec<String> {
        head.lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(n, _)| n.trim().eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_owned())
            .collect()
    };
    assert_eq!(
        values("x-forwarded-for"),
        ["203.0.113.9, 127.0.0.1"],
        "{head}"
    );
    assert_eq!(values("x-forwarded-proto"), ["https"], "{head}");
    assert_eq!(values("x-forwarded-port"), ["443"], "{head}");
    // The client's own `X-Forwarded-Host` goes on as it was sent.
    assert_eq!(values("x-forwarded-host"), ["elsewhere.example"], "{head}");
    assert_eq!(values("forwarded"), Vec::<String>::new(), "{head}");
    assert_eq!(values("x-amzn-trace-id").len(), 1, "{head}");
    assert_eq!(values("host"), [balancer.host()], "{head}");
    // And the balancer adds none of its own.
    let plain = browser.request("GET", "/head", &[], None).text();
    assert!(
        !plain.to_ascii_lowercase().contains("x-forwarded-host"),
        "{plain}"
    );
}

// ---------------------------------------------------------------------
// The files of the guide.

const ALB_FILE: &str = include_str!("../../../tests/cluster/alb/openseat-alb.json");
const GUIDE: &str = include_str!("../../../docs/cluster.md");

/// The text of the code block that follows the line `<!-- file: NAME -->`
/// in the guide.
fn quoted_in_guide(name: &str) -> String {
    let marker = format!("<!-- file: {name} -->\n");
    let at = GUIDE
        .find(&marker)
        .unwrap_or_else(|| panic!("docs/cluster.md has no `{marker}`"));
    let rest = &GUIDE[at + marker.len()..];
    let (fence, rest) = rest.split_once('\n').expect("a fence follows");
    assert!(
        fence.starts_with("```"),
        "a code block follows the marker of {name}"
    );
    let end = rest.find("\n```").expect("the block ends");
    format!("{}\n", &rest[..end])
}

/// [C161(4)] The guide quotes the documented files of the balancers
/// exactly: it is the files that are tested.
#[test]
fn the_guide_quotes_the_files_of_the_balancers_exactly() {
    for (name, file) in [
        ("tests/cluster/alb/openseat-alb.json", ALB_FILE),
        (
            "tests/cluster/traefik/traefik.yml",
            include_str!("../../../tests/cluster/traefik/traefik.yml"),
        ),
        (
            "tests/cluster/traefik/dynamic.yml",
            include_str!("../../../tests/cluster/traefik/dynamic.yml"),
        ),
    ] {
        assert_eq!(
            quoted_in_guide(name),
            file,
            "docs/cluster.md and {name} differ"
        );
    }
}

/// [C161(3)] The reference configuration of an ALB: a target group of
/// HTTP/1.1 whose health check is the Hub's readiness address with the
/// matcher `200`, duration-based stickiness, and a listener that ends TLS.
#[test]
fn the_alb_reference_configuration_names_the_hubs_readiness_address_and_duration_stickiness() {
    let file: serde_json::Value = serde_json::from_str(ALB_FILE).expect("the file is JSON");
    let group = &file["TargetGroup"];
    assert_eq!(
        group["HealthCheckPath"].as_str(),
        Some(openseat_hub::listener::READY_PATH),
        "the check asks the address the Hub answers"
    );
    assert_eq!(group["Matcher"]["HttpCode"], "200");
    assert_eq!(group["Protocol"], "HTTP");
    assert_eq!(group["ProtocolVersion"], "HTTP1");
    let attributes = &file["TargetGroupAttributes"];
    assert_eq!(attributes["stickiness.enabled"], "true");
    assert_eq!(attributes["stickiness.type"], "lb_cookie");
    assert!(
        attributes["stickiness.lb_cookie.duration_seconds"]
            .as_str()
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .is_some_and(|seconds| seconds >= 3600),
        "{attributes}"
    );
    let listeners = file["Listeners"].as_array().unwrap();
    assert!(
        listeners
            .iter()
            .any(|l| l["Protocol"] == "HTTPS" && l["Port"] == 443)
    );
    // The harness's ALB-like mode asks the address of the file.
    assert_eq!(
        cluster::balancer::READY_PATH,
        group["HealthCheckPath"].as_str().unwrap()
    );
}

// ---------------------------------------------------------------------
// Real nodes behind it.

/// [C161(3), C162(2, 4)] A space that runs on any node, behind the
/// ALB-like balancer: each browser stays on its node (the node whose
/// socket answers is the node the balancer chose), the browsers use more
/// than one node, and a WebSocket opened with the browser's cookie is on
/// that node. A node taken out (its Hub stops answering the check) moves
/// its browsers, and the others stay; the node that comes back gets no
/// browser back.
#[test]
fn spaces_on_any_node_keep_their_browsers_and_a_node_taken_out_moves_its_browsers() {
    let test = "spaces_on_any_node_keep_their_browsers";
    let Some(setup) = balanced::start(test, 3, Front::Alb) else {
        return;
    };
    let cluster = &setup.cluster;
    let balancer = cluster.balancer();
    setup.deploy();
    setup.wait_until_every_node_serves();
    balancer.wait_for("every node in", Duration::from_secs(60), |view| {
        (0..3).all(|node| view.standing(node) == Standing::In)
    });
    let host = setup.host_at(balancer.port());
    let mut browsers: Vec<_> = (0..12).map(|_| balancer.browser_at(&host)).collect();
    let mut at = Vec::new();
    let mut used = BTreeSet::new();
    for (number, browser) in browsers.iter_mut().enumerate() {
        let first = setup.page(browser, "/");
        assert_eq!(first.status, 200, "browser {number}: {}", first.text());
        let node = balancer
            .node_of(browser)
            .expect("the balancer set its cookie");
        assert_eq!(
            setup.node_in(&first.text()),
            Some(node),
            "browser {number}: the node that answered is the node the balancer chose: {}",
            first.text()
        );
        assert_eq!(
            first.header("x-harness-node"),
            Some(cluster.node(node).name())
        );
        for _ in 0..4 {
            let again = setup.page(browser, "/");
            assert_eq!(again.status, 200, "{}", again.text());
            assert_eq!(
                setup.node_in(&again.text()),
                Some(node),
                "browser {number} left its node"
            );
        }
        used.insert(node);
        at.push(node);
    }
    assert!(used.len() >= 2, "new browsers are spread: {used:?}");

    // A WebSocket of a browser is at its node.
    let bearer = format!("Bearer {}", setup.token);
    let mut socket = browsers[0].websocket_with("/ws", &[("Authorization", &bearer)]);
    socket.send("hello");
    let echoed = socket.receive(Duration::from_secs(30));
    assert_eq!(setup.node_in(&echoed), Some(at[0]), "{echoed}");
    assert!(echoed.ends_with(": hello"), "{echoed}");
    drop(socket);

    // The node of the first browser stops answering its checks: out, and
    // its browsers go elsewhere while the others stay.
    let victim = at[0];
    cluster.node(victim).freeze(Freeze::HubOnly);
    balancer.wait_for("the node to be out", Duration::from_secs(60), |view| {
        view.standing(victim) == Standing::Out
    });
    for (number, browser) in browsers.iter_mut().enumerate() {
        let reply = setup.page(browser, "/");
        assert_eq!(reply.status, 200, "browser {number}: {}", reply.text());
        let now = balancer.node_of(browser).unwrap();
        assert_eq!(setup.node_in(&reply.text()), Some(now), "browser {number}");
        if at[number] == victim {
            assert_ne!(
                now, victim,
                "browser {number} stayed on the node that is out"
            );
        } else {
            assert_eq!(now, at[number], "browser {number} was moved");
        }
        at[number] = now;
    }
    cluster.node(victim).wake();
    balancer.wait_for("the node to be in", Duration::from_secs(90), |view| {
        view.standing(victim) == Standing::In
    });
    for (number, browser) in browsers.iter_mut().enumerate() {
        let reply = setup.page(browser, "/");
        assert_eq!(reply.status, 200, "browser {number}: {}", reply.text());
        assert_eq!(
            setup.node_in(&reply.text()),
            Some(at[number]),
            "browser {number} moved back"
        );
    }
}

/// One node, started, behind the ALB-like balancer; the file of its
/// configuration is changed by `change` before it starts.
fn one_node_behind_alb(change: impl Fn(String) -> String) -> Cluster {
    let cluster = Cluster::start(ClusterOptions {
        nodes: 1,
        balancer: true,
        alb: true,
        start: StartNodes::None,
        ..ClusterOptions::default()
    });
    let path = cluster.node(0).config_path();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, change(text)).unwrap();
    cluster.node(0).start();
    cluster
}

/// What the Hub says to a request for its own host that came through the
/// balancer: whether it sends `Strict-Transport-Security`, which it does
/// for a request it takes to be TLS.
fn says_tls(cluster: &Cluster) -> bool {
    let balancer = cluster.balancer();
    balancer.wait_for("the node in", Duration::from_secs(60), |view| {
        view.standing(0) == Standing::In
    });
    let mut browser = balancer.browser();
    let reply = browser.get("/api/v1/meta");
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.header("strict-transport-security").is_some()
}

/// [C162(4)] The Hub believes the TLS that the balancer ended when
/// `server.trusted_proxies` holds the balancer's range, and does not when
/// it holds nothing or another range.
#[test]
fn the_hub_believes_tls_from_the_balancer_when_trusted_proxies_holds_its_range() {
    let test = "the_hub_believes_tls_from_the_balancer";
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return;
    }
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let listed = "trusted_proxies = [\"127.0.0.1\"]";
    // A range that holds the balancer's address.
    {
        let cluster = one_node_behind_alb(|text| {
            assert!(text.contains(listed), "{text}");
            text.replace(listed, "trusted_proxies = [\"127.0.0.0/8\"]")
        });
        assert!(says_tls(&cluster), "a range that holds the balancer");
    }
    // Nothing listed.
    {
        let cluster = one_node_behind_alb(|text| text.replace(listed, ""));
        assert!(!says_tls(&cluster), "no trusted proxy");
    }
    // A range that does not hold it.
    {
        let cluster = one_node_behind_alb(|text| {
            text.replace(listed, "trusted_proxies = [\"203.0.113.0/24\"]")
        });
        assert!(!says_tls(&cluster), "another range");
    }
}

/// [M1] A real ALB passes a client's own `X-Forwarded-Host` on, so a Hub
/// that believes the header from its trusted proxy lets any client choose
/// the host a request is routed by: here a space's host, for a request to
/// the Hub's own `/api/v1/meta`. With `server.forwarded_host = false` the
/// Hub routes by `Host` alone and the header changes nothing.
#[test]
fn a_clients_own_forwarded_host_through_the_alb_mode_routes_only_where_the_hub_believes_it() {
    let test = "a_clients_own_forwarded_host_through_the_alb_mode";
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return;
    }
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let listed = "trusted_proxies = [\"127.0.0.1\"]";
    let asked = |cluster: &Cluster| {
        let balancer = cluster.balancer();
        balancer.wait_for("the node in", Duration::from_secs(60), |view| {
            view.standing(0) == Standing::In
        });
        let mut browser = balancer.browser();
        let plain = browser.get("/api/v1/meta");
        assert_eq!(plain.status, 200, "no header: {}", plain.text());
        browser.request(
            "GET",
            "/api/v1/meta",
            &[("X-Forwarded-Host", "spoofed.apps.test")],
            None,
        )
    };
    // Believed (the default): the request is routed to the space host.
    {
        let cluster = one_node_behind_alb(|text| text.to_owned());
        let reply = asked(&cluster);
        assert_ne!(
            reply.status,
            200,
            "the Hub believed a client's X-Forwarded-Host: {}",
            reply.text()
        );
    }
    // Ignored: the Hub's own answer.
    {
        let cluster = one_node_behind_alb(|text| {
            assert!(text.contains(listed), "{text}");
            text.replace(listed, &format!("{listed}\nforwarded_host = false"))
        });
        let reply = asked(&cluster);
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert!(reply.json().is_object(), "{}", reply.text());
    }
}

/// [C162(3)] `openseat-hub check` of a cluster says nothing of balancers
/// while no space is on one node, and warns, naming the space and the
/// guide's section, when one is.
#[test]
fn check_warns_of_a_space_on_one_node_in_a_cluster() {
    let test = "check_warns_of_a_space_on_one_node";
    let Some(setup) = balanced::start(test, 2, Front::Alb) else {
        return;
    };
    let cluster = &setup.cluster;
    setup.deploy();
    let before = cluster.node(0).operator(&["check"]).all();
    assert!(
        before.contains("member `n1`"),
        "the check sees both members: {before}"
    );
    assert!(
        !before.contains("not supported behind AWS Elastic Load Balancing"),
        "{before}"
    );
    setup.deploy_with("holder", "one");
    let after = cluster.node(0).operator(&["check"]).all();
    assert!(
        after.contains("warning: the spaces `holder` are set to run on one node"),
        "{after}"
    );
    assert!(
        after.contains("not supported behind AWS Elastic Load Balancing or Traefik")
            && after.contains("Sticky sessions and scheduled jobs"),
        "{after}"
    );
    assert!(!after.contains("`roam`"), "{after}");
}
