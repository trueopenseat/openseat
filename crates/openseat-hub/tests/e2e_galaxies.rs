//! A galaxy's spaces for real (galaxies design, G-2 and CUJ-GX2): the
//! `openseat-hub` binary with the testing-only `process` backend and the
//! `openseat` CLI. The people who made the spaces of a galaxy leave it; its
//! application goes on serving, its schedule goes on running, and one of
//! its spaces goes to an account that accepts it.
//!
//! The application needs uv, Python at `/usr/local/bin/python3` and a
//! network that reaches the package index; the script needs bash. The test
//! waits for firings of a schedule of every minute, so it takes some
//! minutes.

mod common;

#[path = "common/types_dir.rs"]
mod types_dir;

use common::{ADMIN_PASSWORD, Hub, Ran, Reply};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The longest wait for the next firing, its run and its output.
const FIRING: Duration = Duration::from_secs(180);

/// What `ingest` publishes and `board` answers: the galaxy they are told of.
const INGEST: &str = "#!/bin/bash\nset -eu\n\
    echo \"galaxy=${OPENSEAT_GALAXY-none} id=${OPENSEAT_GALAXY_ID-none}\" \
    > \"$OPENSEAT_OUTPUT_DIR/index.html\"\n";
const BOARD: &str = "import os\n\nfrom fastapi import FastAPI\n\napp = FastAPI()\n\n\n\
    @app.get(\"/\")\ndef root():\n    return {\n\
    \x20       name: os.environ.get(name)\n\
    \x20       for name in (\"OPENSEAT_GALAXY\", \"OPENSEAT_GALAXY_ID\", \"OPENSEAT_INSTANCE\")\n\
    \x20   }\n";

/// A Hub that knows the test type `output-script`, a job whose output is
/// served, and lets a schedule fire every minute.
fn hub(types: &Path) -> Hub {
    let mut hub = Hub::new();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let file = types.join("output-script.star");
    std::fs::copy(fixtures.join("output-type/output-script.star"), &file).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(&format!(
        "\n[content_types]\ndir = \"{}\"\n\n[limits]\nschedule_firings_per_day = 1440\n\n\
         [storage]\nmeasured_quotas = true\n",
        types.display()
    ));
    std::fs::write(hub.config_path(), config).unwrap();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

/// The people of the test and what they do, each with a CLI of their own.
struct Team<'a>(&'a Hub);

impl Team<'_> {
    fn run(&self, who: &str, line: &str) -> Ran {
        let args: Vec<&str> = line.split_whitespace().collect();
        self.0.cli(who, None, &args, None)
    }

    fn done(&self, who: &str, line: &str) -> String {
        self.run(who, line).ok().stdout
    }

    fn data(&self, who: &str, line: &str) -> Value {
        serde_json::from_str(&self.done(who, &format!("--json {line}"))).unwrap()
    }

    fn refused(ran: Ran, code: &str) {
        assert_ne!(ran.code, 0, "{}", ran.all());
        assert!(ran.stderr.contains(code), "{code}: {}", ran.all());
    }

    fn deploy(&self, who: &str, dir: &Path, more: &[&str]) -> Ran {
        self.0
            .cli(who, Some(dir), &[&["deploy"], more].concat(), None)
    }

    fn open(&self, who: &str, space: &str) -> Reply {
        let bearer = format!("Bearer {}", self.0.token(who));
        self.0
            .space(space, "GET", "/", &[("Authorization", &bearer)])
    }

    /// What `board` was told of its galaxy, and its instance.
    fn board(&self, who: &str) -> Value {
        let reply = self.open(who, "board");
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    fn ingest(&self, who: &str) -> String {
        let reply = self.open(who, "ingest");
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.text().trim().to_owned()
    }

    fn runs(&self, who: &str) -> Vec<Value> {
        let token = self.0.token(who);
        let path = "/api/v1/spaces/ingest/runs";
        let reply = self.0.api("GET", path, Some(&token), None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["items"].as_array().unwrap().clone()
    }

    /// Waits for a run of `ingest` that its schedule starts from now on and
    /// that ends well. Nobody asked for it.
    fn next_firing(&self, who: &str) {
        let id = |run: &Value| run["id"].as_str().unwrap().to_owned();
        let before: BTreeSet<String> = self.runs(who).iter().map(id).collect();
        let started = Instant::now();
        loop {
            let runs = self.runs(who);
            let new = runs.iter().find(|run| {
                let over = !matches!(run["state"].as_str(), Some("queued" | "running"));
                over && run["trigger"] == "schedule" && !before.contains(&id(run))
            });
            if let Some(run) = new {
                assert_eq!(run["state"], "succeeded", "{run}");
                assert_eq!(run["requested_by"], Value::Null, "{run}");
                return;
            }
            assert!(started.elapsed() < FIRING, "no firing: {runs:?}");
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

fn project(
    hub: &Hub,
    name: &str,
    content_type: &str,
    more: &str,
    files: &[(&str, &str)],
) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let file = format!(
        "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"{content_type}\"\n{more}"
    );
    std::fs::write(dir.join("openseat.toml"), file).unwrap();
    for (path, text) in files {
        std::fs::write(dir.join(path), text).unwrap();
    }
    dir
}

/// G-2, CUJ-GX2: every member but the owner leaves; what they made goes on,
/// and they open none of it. Then a space leaves the galaxy by an offer, and
/// its program is told of no galaxy any more.
#[test]
fn a_team_keeps_its_spaces_when_people_leave() {
    let types = types_dir::new();
    let hub = hub(types.path());
    let team = Team(&hub);
    for name in ["gown", "gadm", "gpub", "gmem", "pub-plain"] {
        hub.add_account(&hub.token("admin"), name, "publisher");
    }
    // `gpub`, who makes the spaces, is a member by a group; two others are
    // members themselves.
    team.done("admin", "admin groups create team --member gpub");
    team.done("admin", "galaxy create analytics --owner gown");
    for member in [
        "--group team --role publisher",
        "--user gadm --role admin",
        "--user gmem --role member",
    ] {
        team.done("gown", &format!("galaxy members add analytics {member}"));
    }
    let ingest = project(
        &hub,
        "ingest",
        "output-script",
        "\n[job]\nschedule = \"* * * * *\"\n",
        &[("build.sh", INGEST)],
    );
    common::project(&hub, "fastapi", "board");
    let board = project(&hub, "board", "fastapi", "", &[("main.py", BOARD)]);
    const IN: [&str; 2] = ["--galaxy", "analytics"];
    team.deploy("gpub", &ingest, &IN).ok();
    team.deploy("gpub", &board, &IN).ok();
    let galaxy = team.data("gown", "galaxy show analytics")["galaxy"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let of_analytics = format!("galaxy=analytics id={galaxy}");
    for who in ["gown", "gadm", "gpub", "gmem"] {
        assert_eq!(team.ingest(who), of_analytics, "{who}");
        assert_eq!(team.board(who)["OPENSEAT_GALAXY"], "analytics", "{who}");
    }
    assert_eq!(team.open("pub-plain", "ingest").status, 403);
    team.next_firing("gpub");
    let served_by = team.board("gown")["OPENSEAT_INSTANCE"].clone();

    // The maker leaves the group, and then every member but the owner goes.
    team.done("admin", "admin groups remove team gpub");
    for member in ["--group team", "--user gadm", "--user gmem"] {
        team.done("gown", &format!("galaxy members remove analytics {member}"));
    }
    let left = team.data("gown", "galaxy members list analytics");
    let left: Vec<&Value> = left
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["name"])
        .collect();
    assert_eq!(left, [&json!("gown")]);
    for who in ["gpub", "gadm", "gmem"] {
        for space in ["ingest", "board"] {
            assert_eq!(team.open(who, space).status, 403, "{who} {space}");
            let status = team.run(who, &format!("status --space {space}"));
            Team::refused(status, "request.not_found");
        }
        assert_eq!(team.data(who, "galaxy list")["items"], json!([]), "{who}");
    }
    // The galaxy is not there for them, and the name of its space is taken.
    Team::refused(team.deploy("gpub", &ingest, &IN), "galaxy.not_found");
    Team::refused(team.deploy("gpub", &ingest, &[]), "conflict.name_taken");

    // The spaces go on: the same instance answers, and the schedule fires.
    let still = team.board("gown");
    assert_eq!(still["OPENSEAT_GALAXY"], "analytics");
    assert_eq!(still["OPENSEAT_INSTANCE"], served_by);
    team.next_firing("gown");
    assert_eq!(team.ingest("gown"), of_analytics);

    // They leave the galaxy, one after the other, by an offer.
    for space in ["ingest", "board"] {
        team.done("gown", &format!("spaces offer {space} --to pub-plain"));
        assert_eq!(team.open("pub-plain", space).status, 403, "{space}");
        team.done("pub-plain", &format!("spaces accept {space} --yes"));
        let shown = team.data("pub-plain", &format!("status --space {space}"));
        assert_eq!(shown["space"]["owner"], "pub-plain", "{shown}");
        assert_eq!(shown["space"]["active_version"], 1, "{shown}");
        assert_eq!(team.open("gown", space).status, 403, "{space}");
        assert_eq!(team.open("gpub", space).status, 403, "{space}");
    }
    // The application serves all the time, and soon by an instance that was
    // started without the variables of the galaxy.
    let alone = hub.wait_for("board without its galaxy", Duration::from_secs(60), || {
        let board = team.board("pub-plain");
        board["OPENSEAT_GALAXY"].is_null().then_some(board)
    });
    assert_eq!(alone["OPENSEAT_GALAXY_ID"], Value::Null);
    assert_ne!(alone["OPENSEAT_INSTANCE"], served_by);
    // The schedule goes on for the new owner, and its next run is told of no
    // galaxy.
    team.next_firing("pub-plain");
    assert_eq!(team.ingest("pub-plain"), "galaxy=none id=none");
    let counts = &team.data("gown", "galaxy show analytics")["galaxy"]["counts"];
    assert_eq!(counts["spaces"], 0);
}

/// What `ingest` writes to its volume and `board` reads there (DL-23: on
/// `process` the variable names the volume's own directory).
const WRITER: &str = "#!/bin/bash\nset -eu\n\
    if [ -n \"${OPENSEAT_VOLUME_SHARED-}\" ]; then\n\
    \x20   echo \"rows of $OPENSEAT_RUN\" > \"$OPENSEAT_VOLUME_SHARED/rows\"\nfi\n\
    echo written > \"$OPENSEAT_OUTPUT_DIR/index.html\"\n";
const READER: &str = "import os\nfrom pathlib import Path\n\nfrom fastapi import FastAPI\n\n\
    app = FastAPI()\n\n\n\
    @app.get(\"/\")\ndef root():\n\
    \x20   volume = os.environ.get(\"OPENSEAT_VOLUME_SHARED\")\n\
    \x20   rows = Path(volume, \"rows\").read_text() if volume else None\n\
    \x20   return {\"rows\": rows, \"instance\": os.environ[\"OPENSEAT_INSTANCE\"]}\n";

/// The command line and the routes of volumes fit (GX3): a volume is made
/// and mounted in two spaces, one writes and the other reads; it is
/// unmounted, deleted and restored, and what was in it is still there.
#[test]
fn a_volume_is_shared_deleted_and_restored_by_the_command_line() {
    let types = types_dir::new();
    let hub = hub(types.path());
    let team = Team(&hub);
    hub.add_account(&hub.token("admin"), "gown", "publisher");
    team.done("admin", "galaxy create analytics --owner gown");
    let ingest = project(&hub, "ingest", "output-script", "", &[("build.sh", WRITER)]);
    common::project(&hub, "fastapi", "board");
    let board = project(&hub, "board", "fastapi", "", &[("main.py", READER)]);
    for dir in [&ingest, &board] {
        team.deploy("gown", dir, &["--galaxy", "analytics"]).ok();
    }
    let before = team.board("gown");
    assert_eq!(before["rows"], Value::Null);

    // The galaxy has no storage until an administrator gives it some.
    const CREATE: &str = "galaxy volume create analytics shared --size 50MiB --kind process";
    Team::refused(team.run("gown", CREATE), "galaxy.at_limit");
    team.done(
        "admin",
        "admin galaxies bounds analytics --volume-quota 1GiB",
    );
    let made = team.done("gown", CREATE);
    assert!(made.contains("Created the volume `shared`."), "{made}");
    assert!(made.contains("NOT enforced"), "{made}");

    // `ingest` has no instance, so its mount is made at once; that of
    // `board`, which serves, replaces its instance.
    let mounted = team.done("gown", "galaxy volume mount analytics shared ingest");
    assert!(
        mounted.contains("no instance had to be replaced"),
        "{mounted}"
    );
    team.done("gown", "run ingest --wait");
    let mounted = team.done(
        "gown",
        "galaxy volume mount analytics shared board --read-only",
    );
    assert!(mounted.contains("the instances were replaced"), "{mounted}");
    let after = team.board("gown");
    let rows = after["rows"].as_str().unwrap().to_owned();
    assert!(rows.starts_with("rows of "), "{after}");
    assert_ne!(after["instance"], before["instance"]);

    let shown = team.data("gown", "galaxy volume show analytics shared --measure");
    assert_eq!(shown["mounts"].as_array().unwrap().len(), 2, "{shown}");
    assert!(shown["used"].as_u64().unwrap() > 0, "{shown}");
    let shown = team.data("gown", "galaxy show analytics");
    assert_eq!(shown["volumes"][0]["name"], "shared", "{shown}");
    let status = team.done("admin", "admin status");
    assert!(
        status.contains("volumes: quotas are NOT enforced"),
        "{status}"
    );

    for space in ["ingest", "board"] {
        let line = format!("galaxy volume unmount analytics shared {space}");
        team.done("gown", &line);
    }
    assert_eq!(team.board("gown")["rows"], Value::Null);
    let gone = team.data("gown", "galaxy volume delete analytics shared --yes");
    assert_eq!(gone["state"], "deleting", "{gone}");
    let until = gone["delete_after"].as_str().unwrap();
    let shown = team.done("gown", "galaxy volume show analytics shared");
    assert!(
        shown.contains(&format!("restore:  until {until}")),
        "{shown}"
    );
    const RESTORE: &str = "galaxy volume restore analytics shared";
    Team::refused(team.run("gown", RESTORE), "auth.forbidden");
    team.done("admin", RESTORE);
    team.done("gown", "galaxy volume mount analytics shared board");
    assert_eq!(team.board("gown")["rows"], rows);
}
