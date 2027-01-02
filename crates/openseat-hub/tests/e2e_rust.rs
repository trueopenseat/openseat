//! Rust content for real: the `openseat-hub` binary with the testing-only
//! `process` backend, the `openseat` CLI and a Rust toolchain.
//!
//! The toolchain is `OPENSEAT_TEST_CARGO` when it is set, else the `cargo`
//! that builds the tests (`common/toolchain.rs`). The fixtures are
//! `tests/fixtures/rust-std` and `script-rust`, which have no
//! dependencies, so no network is needed. The last tests are of finished
//! programs that a publisher uploads (RS6): their Hub lists no toolchain.
//!
//! The same tests on the systemd backend, with a dependency from crates.io,
//! are in `e2e_systemd_rust.rs`.

mod common;

use common::toolchain::{TestToolchain, toolchain_or_skip};
use common::{ADMIN_PASSWORD, FINISHED, Hub, Ran, finished_program, finished_project, sha256};
use std::path::{Path, PathBuf};

const HOST: &str = "content.test";

/// A Hub on `process` that lists the test toolchain, with its content on
/// the one host, started, and the administrator signed in.
fn rust_hub(toolchain: &TestToolchain) -> Hub {
    let mut hub = Hub::with_content(&format!("mode = \"host\"\nhost = \"{HOST}\"\n"));
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(&format!(
        "\n[[interpreters.rust]]\nversion = \"{}\"\npath = \"{}\"\n",
        toolchain.release,
        toolchain.cargo.display()
    ));
    std::fs::write(hub.config_path(), config).unwrap();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

fn admin(hub: &Hub, cwd: Option<&Path>, args: &[&str]) -> Ran {
    hub.cli("admin", cwd, args, None)
}

/// A copy of a fixture, with the project file of the type and space.
fn project(hub: &Hub, fixture: &str, space: &str, content_type: &str, more: &str) -> PathBuf {
    common::typed_project(hub, fixture, space, content_type, more)
}

/// What the space answers to its administrator.
fn get(hub: &Hub, space: &str, path: &str) -> common::Reply {
    let bearer = format!("Bearer {}", hub.token("admin"));
    common::http(
        hub.port,
        "GET",
        &format!("{HOST}:{}", hub.port),
        &format!("/s/{space}{path}"),
        &[("Authorization", &bearer)],
        None,
    )
}

#[test]
fn rust_std_is_deployed_served_and_reused() {
    let Some(toolchain) = toolchain_or_skip("rust_std_is_deployed_served_and_reused") else {
        return;
    };
    let hub = rust_hub(&toolchain);
    let space = "rust-std-fixture";
    let dir = project(&hub, "rust-std", space, "rust", "");

    let first = admin(&hub, Some(&dir), &["deploy"]).ok();
    for expected in [
        "compile  this backend does not close the network",
        "binary   rust-std,",
        &format!(" with {} {}", toolchain.cargo.display(), toolchain.release),
    ] {
        assert!(
            first.all().contains(expected),
            "no `{expected}` in:\n{}",
            first.all()
        );
    }
    assert_eq!(get(&hub, space, "/").text(), "hello");
    assert_eq!(get(&hub, space, "/me").text(), "admin");
    assert_eq!(
        get(&hub, space, "/prefix").text(),
        format!("/s/{space}|/prefix")
    );

    // Only the capacity changed: the environment is reused, nothing builds.
    std::fs::write(
        dir.join("openseat.toml"),
        format!("schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"rust\"\n\n[capacity]\nmax_instances = 2\n"),
    )
    .unwrap();
    let second = admin(&hub, Some(&dir), &["deploy"]).ok();
    assert!(
        second
            .all()
            .contains("the environment exists already; nothing is built"),
        "{}",
        second.all()
    );
    assert!(
        !second
            .all()
            .contains("compile  this backend does not close the network"),
        "{}",
        second.all()
    );
    assert_eq!(get(&hub, space, "/").text(), "hello");

    // A changed source file is built again.
    let main = dir.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, text.replace("\"hello\"", "\"hello again\"")).unwrap();
    let third = admin(&hub, Some(&dir), &["deploy"]).ok();
    assert!(
        third
            .all()
            .contains("compile  this backend does not close the network"),
        "{}",
        third.all()
    );
    assert_eq!(get(&hub, space, "/").text(), "hello again");
}

/// D27: a Hub without the kind `systemd` starts with `curated` and builds as
/// with `none`: the environment of before is used again, so its key is the
/// same, and nothing is kept.
#[test]
fn a_cache_has_no_effect_on_the_process_kind() {
    let Some(toolchain) = toolchain_or_skip("a_cache_has_no_effect_on_the_process_kind") else {
        return;
    };
    let mut hub = rust_hub(&toolchain);
    let space = "rust-std-fixture";
    let dir = project(&hub, "rust-std", space, "rust", "");
    admin(&hub, Some(&dir), &["deploy"]).ok();

    hub.stop();
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str("\n[cache]\nstrategy = \"curated\"\n");
    std::fs::write(hub.config_path(), config).unwrap();
    hub.start();
    let reused = "the environment exists already; nothing is built";
    for args in [&["deploy"][..], &["deploy", "--clean-build"]] {
        let again = admin(&hub, Some(&dir), args).ok();
        assert!(again.all().contains(reused), "{args:?}: {}", again.all());
    }
    let changed = dir.join("src/main.rs");
    let text = std::fs::read_to_string(&changed).unwrap();
    std::fs::write(&changed, text.replace("\"hello\"", "\"hello again\"")).unwrap();
    admin(&hub, Some(&dir), &["deploy"]).ok();
    assert_eq!(get(&hub, space, "/").text(), "hello again");
    assert!(!hub.dir.path().join("data/cache/cargo").exists());

    // The command works all the same, and asks nothing.
    let cleared = admin(&hub, Some(&dir), &["cache", "clear"]).ok();
    let said = format!("The cache of `{space}` is cleared (");
    assert!(cleared.all().contains(&said), "{}", cleared.all());
    assert!(!cleared.all().contains("deploy again"), "{}", cleared.all());
}

#[test]
fn script_rust_runs_on_demand_with_its_parameter() {
    let Some(toolchain) = toolchain_or_skip("script_rust_runs_on_demand_with_its_parameter") else {
        return;
    };
    let hub = rust_hub(&toolchain);
    let space = "script-rust-fixture";
    let dir = project(
        &hub,
        "script-rust",
        space,
        "script-rust",
        "\n[params.region]\ntype = \"string\"\ndefault = \"north\"\nchoices = [\"north\", \"south\"]\n",
    );
    admin(&hub, Some(&dir), &["deploy"]).ok();
    let south = admin(
        &hub,
        Some(&dir),
        &["run", "--param", "region=south", "--follow"],
    )
    .ok();
    assert!(south.stdout.contains("report for south"), "{}", south.all());
    let north = admin(&hub, Some(&dir), &["run", "--follow"]).ok();
    assert!(north.stdout.contains("report for north"), "{}", north.all());
}

#[test]
fn an_unlisted_toolchain_is_refused_listing_what_is_installed() {
    let Some(toolchain) =
        toolchain_or_skip("an_unlisted_toolchain_is_refused_listing_what_is_installed")
    else {
        return;
    };
    let hub = rust_hub(&toolchain);
    let space = "rust-nightly-fixture";
    let dir = project(
        &hub,
        "rust-std",
        space,
        "rust",
        "\n[runtime]\nrust = \"nightly\"\n",
    );
    let failed = admin(&hub, Some(&dir), &["deploy"]);
    assert_eq!(failed.code, 1, "{}", failed.all());
    assert!(
        failed.all().contains("restore.interpreter_unavailable"),
        "{}",
        failed.all()
    );
    assert!(
        failed.all().contains(&toolchain.release),
        "the message does not list {}: {}",
        toolchain.release,
        failed.all()
    );
}

// ------------------------------------------------------- uploaded programs

/// The permissions of the custom space role `binary-deployer`. `openseat
/// deploy` reads the deployment's log to its end, hence the third.
const UPLOADS: [&str; 4] = [
    "space.open",
    "space.deploy",
    "space.logs.read",
    "space.deploy_binary",
];

/// A Hub on `process` that lists no Rust toolchain, with the operator's
/// switch as given, the administrator, and the publishers `pub-owner` and
/// `mgr`, each signed in as the profile of its name.
fn uploads_hub(on: bool) -> Hub {
    let mut hub = Hub::with_content(&format!("mode = \"host\"\nhost = \"{HOST}\"\n"));
    hub.allow_uploads(on);
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    for name in ["pub-owner", "mgr"] {
        hub.add_account(&hub.token("admin"), name, "publisher");
    }
    hub
}

fn restarted(hub: &mut Hub, on: bool) {
    hub.stop();
    hub.allow_uploads(on);
    hub.start();
}

/// Makes the space role `binary-deployer`, as the administrator.
fn make_uploading_role(hub: &Hub) {
    let body = serde_json::json!({
        "kind": "space", "name": "binary-deployer", "permissions": UPLOADS,
    });
    let made = hub.api(
        "POST",
        "/api/v1/roles",
        Some(&hub.token("admin")),
        Some(&body.to_string()),
    );
    assert_eq!(made.status, 201, "{}", made.text());
}

fn grant(hub: &Hub, by: &str, space: &str, user: &str, role: &str) {
    let grant = [
        "access", "grant", "--user", user, "--role", role, "--space", space,
    ];
    hub.cli(by, None, &grant, None).ok();
}

/// Asserts that the command line ended with `binary.not_allowed`, and that
/// its message says why.
fn not_allowed(ran: &Ran, why: &str) {
    let all = ran.all();
    assert_eq!(ran.code, 1, "{all}");
    assert!(
        all.contains("binary.not_allowed") && all.contains(why),
        "no `{why}` in: {all}"
    );
}

/// The numbers of the space's versions, the newest first, with the SHA-256
/// of each uploaded program.
fn programs(hub: &Hub, space: &str) -> Vec<(u64, Option<String>)> {
    let path = format!("/api/v1/spaces/{space}/versions");
    let answer = hub.api("GET", &path, Some(&hub.token("admin")), None);
    assert_eq!(answer.status, 200, "{}", answer.text());
    let sha =
        |version: &serde_json::Value| version["program"]["sha256"].as_str().map(str::to_owned);
    answer.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|version| (version["number"].as_u64().unwrap(), sha(version)))
        .collect()
}

/// The line of a command's table that begins with `first`, as its cells.
fn row<'a>(ran: &'a Ran, first: &str) -> Vec<&'a str> {
    let line = ran
        .stdout
        .lines()
        .find(|line| line.split_whitespace().next() == Some(first));
    line.unwrap_or_else(|| panic!("no row `{first}` in:\n{}", ran.all()))
        .split_whitespace()
        .collect()
}

/// The way of an uploaded program with a real Hub (G-4): who may bring one,
/// that it is served with no toolchain, what the command line and `check`
/// say of it, and what the operator's switch stops when it is turned off.
#[test]
fn an_uploaded_program_is_deployed_served_and_listed() {
    const TEST: &str = "an_uploaded_program_is_deployed_served_and_listed";
    let Some(toolchain) = toolchain_or_skip(TEST) else {
        return;
    };
    let mut hub = uploads_hub(false);
    let publishers = hub.dir.path().join("publishers-machine");
    let program = common::built_by_its_publisher(&toolchain, &publishers, "hello", false);
    let second = common::built_by_its_publisher(&toolchain, &publishers, "second", true);
    let dir = finished_project(&hub, "sales", "rust", &program);
    let deploy = |hub: &Hub, who: &str| hub.cli(who, Some(&dir), &["deploy"], None);

    // The switch is off: nobody may, whatever their role.
    for who in ["pub-owner", "admin"] {
        not_allowed(&deploy(&hub, who), "`rust.allow_binary` is `false`");
    }

    restarted(&mut hub, true);
    let first = deploy(&hub, "pub-owner").ok();
    for expected in [
        "this program was not built by the Hub",
        &format!("sha256 {}", sha256(&program)),
        " with the uploaded program `hello`",
    ] {
        assert!(first.all().contains(expected), "{}", first.all());
    }
    assert!(!first.all().contains("compile "), "{}", first.all());
    assert_eq!(get(&hub, "sales", "/").text(), "hello");
    assert_eq!(get(&hub, "sales", "/me").text(), "admin");

    // A collaborator may deploy, and may not bring a program; with the
    // custom role they may.
    make_uploading_role(&hub);
    grant(&hub, "pub-owner", "sales", "mgr", "collaborator");
    not_allowed(
        &deploy(&hub, "mgr"),
        "lacks the permission `space.deploy_binary`",
    );
    grant(&hub, "admin", "sales", "mgr", "binary-deployer");
    std::fs::write(dir.join(FINISHED), &second).unwrap();
    let ran = deploy(&hub, "mgr").ok();
    assert!(ran.all().contains("static-pie"), "{}", ran.all());
    assert_eq!(get(&hub, "sales", "/").text(), "second");
    assert_eq!(
        programs(&hub, "sales"),
        [(2, Some(sha256(&second))), (1, Some(sha256(&program)))]
    );

    // What the command line shows of it: `versions`, `status` and the
    // administrator's list. A hash is cut to 12 characters there.
    let short = |program: &[u8]| format!("{}\u{2026},", &sha256(program)[..12]);
    let versions = admin(&hub, None, &["versions", "--space", "sales"]).ok();
    assert!(versions.stdout.contains("PROGRAM"), "{}", versions.stdout);
    for (number, program) in [("1", &program), ("2", &second)] {
        let cells = row(&versions, number);
        assert!(cells.contains(&short(program).as_str()), "{cells:?}");
    }
    let status = admin(&hub, None, &["status", "--space", "sales"]).ok();
    let line = |ran: &Ran, start: &str| -> String {
        let line = ran.stdout.lines().find(|line| line.starts_with(start));
        line.unwrap_or_else(|| panic!("no line `{start}` in:\n{}", ran.all()))
            .to_owned()
    };
    let says = line(&status, "program:");
    assert!(
        says.contains(&format!("uploaded, sha256 {}", short(&second))),
        "{says}"
    );
    let listed = |hub: &Hub| {
        let listed = admin(hub, None, &["admin", "binaries"]).ok();
        let cells = row(&listed, "sales");
        assert_eq!(cells[1], "2", "{cells:?}");
        assert!(cells.contains(&short(&second).as_str()), "{cells:?}");
        assert!(cells.contains(&std::env::consts::ARCH), "{cells:?}");
        assert!(cells.contains(&"mgr"), "{cells:?}");
    };
    listed(&hub);
    // With the switch on nothing is said of it in the Hub's status.
    let status = admin(&hub, None, &["admin", "status"]).ok();
    assert!(!status.stdout.contains("programs:"), "{}", status.stdout);

    // The event log names each program that went into service, and by whom.
    let events = hub.api(
        "GET",
        "/api/v1/spaces/sales/events?limit=200",
        Some(&hub.token("admin")),
        None,
    );
    let events = events.json();
    let mut deployed: Vec<_> = events["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "binary.deployed")
        .map(|event| event["detail"]["sha256"].as_str().unwrap().to_owned())
        .collect();
    deployed.sort();
    let mut expected = [sha256(&program), sha256(&second)];
    expected.sort();
    assert_eq!(deployed, expected, "{events}");

    // Off again: it serves on, is restarted and configured, and is named.
    restarted(&mut hub, false);
    assert_eq!(get(&hub, "sales", "/").text(), "second");
    let set = [
        "settings",
        "set",
        "capacity.max_instances=2",
        "--space",
        "sales",
    ];
    hub.cli("pub-owner", None, &set, None).ok();
    hub.cli("pub-owner", None, &["restart", "--space", "sales"], None)
        .ok();
    assert_eq!(get(&hub, "sales", "/").text(), "second");
    let back = ["rollback", "1", "--space", "sales"];
    not_allowed(
        &hub.cli("pub-owner", None, &back, None),
        "`rust.allow_binary` is `false`",
    );
    not_allowed(&deploy(&hub, "pub-owner"), "`rust.allow_binary` is `false`");
    assert_eq!(programs(&hub, "sales").len(), 2);
    listed(&hub);
    let status = admin(&hub, None, &["admin", "status"]).ok();
    let says = line(&status, "programs:");
    assert!(says.contains("sales"), "{says}");
    let check = hub.operator(&["check"]);
    let says = line(&check, "uploaded programs:");
    assert!(says.contains("`sales`"), "{says}");
}

/// A token uploads a program only where its entry says and its account may,
/// for a deployment and for a rollback (RS-37, RS-38). The Hub checks a
/// job's program as a service's, and starts nothing here.
#[test]
fn a_token_uploads_only_where_its_entry_says() {
    let hub = uploads_hub(true);
    make_uploading_role(&hub);
    let count = std::cell::Cell::new(0);
    // Deploys another program to the space with the token, by the CLI.
    let deploy = |token: &str, space: &str| -> Ran {
        count.set(count.get() + 1);
        let program = finished_program(&format!("build {}", count.get()));
        let dir = finished_project(&hub, space, "script-rust", &program);
        let mut command = common::cli_command(&hub.dir.path().join("cli/token"), &["deploy"]);
        command
            .current_dir(dir)
            .env("OPENSEAT_SERVER", hub.hub_origin())
            .env("OPENSEAT_TOKEN", token);
        common::run(command, None)
    };
    let owner = hub.token("pub-owner");
    for space in ["sales", "other"] {
        deploy(&owner, space).ok();
    }
    grant(&hub, "pub-owner", "sales", "mgr", "collaborator");
    const LACKS: &str = "the token of this request does not cover `space.deploy_binary`";

    // Both permissions, in one space, and the log that the CLI reads.
    let both = [
        "space.deploy:sales",
        "space.deploy_binary:sales",
        "space.logs.read:sales",
    ];
    let both = hub.entry_token(&owner, &both);
    deploy(&both, "sales").ok();
    let other = deploy(&both, "other");
    // It may not open that space, so nothing of a program is said.
    assert_ne!(other.code, 0, "{}", other.all());
    assert!(
        other.all().contains("does not cover `space.open`"),
        "{}",
        other.all()
    );
    assert_eq!(programs(&hub, "other").len(), 1, "{}", other.all());
    // It reaches the other space, and may bring a program to the first only.
    let uneven = [
        "space.deploy:sales",
        "space.deploy_binary:sales",
        "space.deploy:other",
    ];
    let uneven = hub.entry_token(&owner, &uneven);
    not_allowed(&deploy(&uneven, "other"), LACKS);
    // The one permission alone.
    let deploys = hub.entry_token(&owner, &["space.deploy:sales", "space.logs.read:sales"]);
    not_allowed(&deploy(&deploys, "sales"), LACKS);
    // The word of before gives what the account may.
    let word = hub.entry_token(&owner, &["deploy:sales"]);
    deploy(&word, "sales").ok();
    let word = hub.entry_token(&hub.token("mgr"), &["deploy"]);
    not_allowed(
        &deploy(&word, "sales"),
        "lacks the permission `space.deploy_binary`",
    );

    // A role in a token: the token follows a change of the role, though the
    // account, the space's owner, may all the while.
    let role = hub.entry_token(&owner, &["space-role:binary-deployer:sales"]);
    deploy(&role, "sales").ok();
    let edit = |change: &str| {
        let edit = ["admin", "roles", "edit", "binary-deployer", "--yes", change];
        admin(&hub, None, &[&edit[..], &["space.deploy_binary"]].concat()).ok();
    };
    edit("--remove");
    not_allowed(&deploy(&role, "sales"), LACKS);
    edit("--add");
    deploy(&role, "sales").ok();

    // A rollback is asked as a deployment is.
    let versions = programs(&hub, "sales");
    assert_eq!(versions.len(), 5, "{versions:?}");
    let active = || {
        let space = hub.api("GET", "/api/v1/spaces/sales", Some(&owner), None);
        space.json()["active_version"].clone()
    };
    let back = |token: &str| {
        hub.api(
            "POST",
            "/api/v1/spaces/sales/versions/1/activate",
            Some(token),
            Some("{}"),
        )
    };
    let served = active();
    let refused = back(&deploys);
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(refused.json()["code"], "binary.not_allowed");
    assert!(refused.text().contains(LACKS), "{}", refused.text());
    assert_eq!(active(), served);
    let taken = back(&both);
    assert_eq!(taken.status, 202, "{}", taken.text());
    let started = std::time::Instant::now();
    while active() == served {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "version 1 is not active: {}",
            active()
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
