//! A real move between the two kinds that move spaces (piece 4.3-K, C78):
//! a FastAPI space with data moves from a `systemd` backend to a `podman`
//! backend of the same Hub and back. The space's own instance writes the
//! data and reads it after each move: its files, their modes, its links,
//! an empty directory and a nested file are unchanged, and every entry is
//! the instance's own. A failure made on purpose at a step of the move
//! leaves the space on its source, serving, with its data.
//!
//! Host test, for a host with both backends: systemd as the service
//! manager with the helper listening on its socket, and the `podman`
//! kind's set-up with the runtime user's socket. The helper's
//! configuration, in `OPENSEAT_HOST_CONFIG`, has a `systemd` backend
//! named `sys` (the default) and a `podman` backend named `pod` with the
//! test image; the test runs as the Hub's user. `tests/research/podman-43f.sh`
//! (section MOVE, the hosted `podman` job) arranges all of it. Without it
//! the test FAILS, unless `OPENSEAT_SKIP_HOST_TESTS=1` asks for the skip by
//! name.
//!
//! Each check prints one line, `F43-CHECK|<check>|<what was seen>` when it
//! passed and `F43-FAILED|<check>|<what was seen>` when not, with what is
//! needed to find the cause from the log alone (the CLI's output, the
//! space's tree as its instance saw it, the Hub's log at the end). A check
//! that fails does not stop the others where they can still run; the test
//! fails at the end.

mod common;

use common::{ADMIN_PASSWORD, Hub, host_config, missing_controllers, project};
use openseat_types::helper_protocol::HELPER_SOCKET;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
const SPACE: &str = "moved-space";
/// The `podman` kind's socket directory, as its set-up makes it.
const PODMAN_SOCKET: &str = "/run/openseat-podman/podman.sock";

/// The application: it writes the tree a move must carry under
/// `OPENSEAT_DATA_DIR`, and shows what it sees there.
const MAIN_PY: &str = r##"import os
import socket
import stat

from fastapi import FastAPI, HTTPException

app = FastAPI()


def data():
    return os.environ["OPENSEAT_DATA_DIR"]


def at(name):
    return os.path.join(data(), name)


@app.get("/")
def root():
    return {
        "fixture": "move",
        "data": data(),
        "uid": os.getuid(),
        "instance": os.environ.get("OPENSEAT_INSTANCE"),
    }


@app.post("/fill")
def fill():
    os.makedirs(at("sub/deeper"), exist_ok=True)
    os.makedirs(at("empty"), exist_ok=True)
    for name, text, mode in [
        ("private.txt", "only mine\n", 0o600),
        ("run.sh", "#!/bin/sh\necho moved\n", 0o755),
        ("sub/deeper/nested.txt", "nested\n", 0o644),
    ]:
        with open(at(name), "w") as f:
            f.write(text)
        os.chmod(at(name), mode)
    os.chmod(at("sub"), 0o750)
    for target, name in [("/etc/passwd", "out-link"), ("sub/deeper/nested.txt", "in-link")]:
        if not os.path.islink(at(name)):
            os.symlink(target, at(name))
    return tree()


@app.get("/tree")
def tree():
    me = os.getuid()
    entries, others = [], []
    for top, dirs, files in os.walk(data()):
        dirs.sort()
        for name in sorted(dirs + files):
            path = os.path.join(top, name)
            rel = os.path.relpath(path, data())
            st = os.lstat(path)
            if st.st_uid != me:
                others.append(rel)
            mode = stat.S_IMODE(st.st_mode)
            if stat.S_ISLNK(st.st_mode):
                entries.append([rel, "link", 0, os.readlink(path)])
            elif stat.S_ISDIR(st.st_mode):
                entries.append([rel, "dir", mode, ""])
            elif stat.S_ISREG(st.st_mode):
                with open(path) as f:
                    entries.append([rel, "file", mode, f.read()])
            else:
                entries.append([rel, "other", mode, ""])
    entries.sort()
    return {"entries": entries, "not_mine": others, "uid": me}


@app.post("/append")
def append():
    with open(at("log.txt"), "a") as f:
        f.write("written by %d\n" % os.getuid())
    with open(at("log.txt")) as f:
        return {"lines": f.read().splitlines()}


@app.post("/special/{kind}")
def special(kind: str):
    if kind == "fifo":
        os.mkfifo(at("a-pipe"), 0o600)
    elif kind == "hardlink":
        os.link(at("private.txt"), at("second-name"))
    elif kind == "socket":
        s = socket.socket(socket.AF_UNIX)
        s.bind(at("a-socket"))
        s.close()
    else:
        raise HTTPException(404)
    return tree()


@app.delete("/special/{kind}")
def unspecial(kind: str):
    name = {"fifo": "a-pipe", "hardlink": "second-name", "socket": "a-socket"}.get(kind)
    if name is None:
        raise HTTPException(404)
    if os.path.lexists(at(name)):
        os.unlink(at(name))
    return tree()
"##;

/// Why this machine cannot run the test, or `None` when it can.
fn missing() -> Option<String> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Some("systemd is not this machine's service manager".to_owned());
    }
    if !Path::new(HELPER_SOCKET).exists() {
        return Some(format!(
            "openseat-helper is not listening on {HELPER_SOCKET}"
        ));
    }
    if !Path::new(PODMAN_SOCKET).exists() {
        return Some(format!(
            "the runtime user's Podman is not listening on {PODMAN_SOCKET}"
        ));
    }
    if std::env::var_os("OPENSEAT_HOST_CONFIG").is_none() {
        return Some("OPENSEAT_HOST_CONFIG names no configuration with both backends".to_owned());
    }
    None
}

/// Decides between running, skipping and failing. Returns whether to run.
fn can_run(missing: Option<String>, skip: Option<&str>) -> Result<bool, String> {
    match (missing, skip) {
        (None, _) => Ok(true),
        (Some(why), Some("1")) => {
            eprintln!("SKIPPED: the end-to-end test of moves did not run: {why}");
            Ok(false)
        }
        (Some(why), _) => Err(format!(
            "the end-to-end test of moves cannot run here: {why}. Run it on a host with both \
             backends (`tests/research/podman-43f.sh MOVE`, the hosted `podman` job). Set \
             {SKIP_VARIABLE}=1 only where a skipped test is acceptable and visible"
        )),
    }
}

/// The checks of the run: each says what it saw on its own line.
#[derive(Default)]
struct Checks {
    failed: Vec<String>,
}

impl Checks {
    /// Runs one check: `Ok` with what it saw, or `Err` with why not.
    fn check(&mut self, name: &str, check: impl FnOnce() -> Result<String, String>) -> bool {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check));
        let result = match caught {
            Ok(result) => result,
            Err(panic) => Err(format!(
                "it panicked: {}",
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default()
            )),
        };
        match result {
            Ok(seen) => {
                println!("F43-CHECK|{name}|{}", one_line(&seen));
                true
            }
            Err(why) => {
                println!("F43-FAILED|{name}|{}", one_line(&why));
                self.failed.push(name.to_owned());
                false
            }
        }
    }

    /// A check that cannot run because an earlier one failed.
    fn not_reached(&mut self, name: &str, because: &str) {
        println!("F43-FAILED|{name}|not reached: {because}");
        self.failed.push(name.to_owned());
    }
}

/// Text on one line, for a check's line: line ends shown as ` / `.
fn one_line(text: &str) -> String {
    text.trim()
        .replace('\r', "")
        .replace('\n', " / ")
        .chars()
        .take(4000)
        .collect()
}

/// The Hub of the test: the helper's configuration with this test's port,
/// all protections required that this host can enforce, and the
/// administrator signed in.
fn serving_hub() -> Result<Hub, String> {
    let path = std::env::var_os("OPENSEAT_HOST_CONFIG")
        .map(PathBuf::from)
        .unwrap();
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut config: toml::Table = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let backends: Vec<(String, String)> = config
        .get("backends")
        .and_then(toml::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|b| {
                    Some((
                        b.get("name")?.as_str()?.to_owned(),
                        b.get("kind")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    for wanted in [("sys", "systemd"), ("pod", "podman")] {
        if !backends.iter().any(|(n, k)| n == wanted.0 && k == wanted.1) {
            return Err(format!(
                "{} has no backend `{}` of the kind `{}`; its backends are {backends:?}",
                path.display(),
                wanted.0,
                wanted.1
            ));
        }
    }
    let controllers = missing_controllers();
    if !controllers.is_empty() {
        println!(
            "NOT VERIFIED HERE: resource limits of the units: this host's control groups have no \
             {} controller; the other protections are required",
            controllers.join(", ")
        );
        let isolation = config
            .entry("isolation")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(isolation) = isolation.as_table_mut() {
            isolation.insert(
                "require".into(),
                toml::Value::Array(
                    [
                        "fs_isolation",
                        "distinct_identity",
                        "survives_hub_restart",
                        "network_policy",
                        "peer_isolation",
                    ]
                    .iter()
                    .map(|s| toml::Value::String((*s).to_owned()))
                    .collect(),
                ),
            );
        }
    }
    common::accept_podman_version(&mut config);
    let mut hub = Hub::with_config(|_, port| {
        if let Some(server) = config.get_mut("server").and_then(toml::Value::as_table_mut) {
            server.insert(
                "listen".into(),
                toml::Value::String(format!("127.0.0.1:{port}")),
            );
        }
        toml::to_string(&config).unwrap()
    });
    let check = hub.operator(&["check"]);
    if check.code != 0 {
        return Err(format!("`openseat-hub check` failed: {}", check.all()));
    }
    let made = hub.operator(&["init-admin"]);
    let otp = if made.code == 0 {
        Some(made.stdout.trim().to_owned())
    } else if made.all().contains("already has an administrator") {
        None
    } else {
        return Err(format!("`init-admin` failed: {}", made.all()));
    };
    hub.start();
    let signed = match otp.as_deref() {
        Some(otp) => hub.login("admin", "admin", otp, Some(ADMIN_PASSWORD), true),
        None => hub.login("admin", "admin", ADMIN_PASSWORD, None, true),
    };
    if signed.code != 0 {
        return Err(format!(
            "the administrator cannot sign in: {}",
            signed.all()
        ));
    }
    Ok(hub)
}

/// A request to the space with the administrator's token, until it is
/// answered with 200 or the time is up; the reply's JSON.
fn ask(hub: &Hub, method: &str, path: &str) -> Result<serde_json::Value, String> {
    let bearer = format!("Bearer {}", hub.token("admin"));
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let reply = hub.space(SPACE, method, path, &[("Authorization", &bearer)]);
        if reply.status == 200 {
            return Ok(reply.json());
        }
        if std::time::Instant::now() > deadline {
            return Err(format!(
                "{method} {path} answered {}: {}",
                reply.status,
                reply.text()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The space as the API shows it.
fn space_record(hub: &Hub) -> serde_json::Value {
    hub.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}"),
        Some(&hub.token("admin")),
        None,
    )
    .json()
}

/// The space's active version: its backend and its image.
fn active_version(hub: &Hub) -> serde_json::Value {
    let versions = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{SPACE}/versions"),
            Some(&hub.token("admin")),
            None,
        )
        .json();
    versions["items"]
        .as_array()
        .and_then(|items| items.iter().find(|v| v["active"] == true).cloned())
        .unwrap_or(serde_json::Value::Null)
}

/// The space's tree as its instance sees it, without the entries named.
fn tree_without(hub: &Hub, leave_out: &[&str]) -> Result<serde_json::Value, String> {
    let mut tree = ask(hub, "GET", "/tree")?;
    if let Some(entries) = tree["entries"].as_array_mut() {
        entries.retain(|e| !leave_out.iter().any(|n| e[0] == *n));
    }
    Ok(tree)
}

/// A move with the CLI, as an operator asks it: the CLI waits for its end.
fn move_to(hub: &Hub, to: &str) -> common::Ran {
    hub.cli(
        "admin",
        None,
        &[
            "admin",
            "rebuild",
            SPACE,
            "--to-backend",
            to,
            "--allow-weaker",
        ],
        None,
    )
}

/// The space is on `backend`, its active version too, and it serves.
fn on(hub: &Hub, backend: &str) -> Result<String, String> {
    let space = space_record(hub);
    let version = active_version(hub);
    if space["backend"] != backend || version["backend"] != backend {
        return Err(format!(
            "the space is on {} and its active version on {}, not on `{backend}`: {space} {version}",
            space["backend"], version["backend"]
        ));
    }
    let root = ask(hub, "GET", "/")?;
    Ok(format!(
        "on `{backend}`, version {} (image {}), serving as user {}",
        version["number"], version["image"], root["uid"]
    ))
}

/// The tree is what it was, and every entry is the instance's own.
fn same_tree(hub: &Hub, wanted: &serde_json::Value, leave_out: &[&str]) -> Result<String, String> {
    let now = tree_without(hub, leave_out)?;
    if now["entries"] != wanted["entries"] {
        return Err(format!(
            "the tree differs. Before: {}. Now: {}",
            wanted["entries"], now["entries"]
        ));
    }
    if now["not_mine"].as_array().is_none_or(|l| !l.is_empty()) {
        return Err(format!(
            "entries not of the instance's user {}: {}",
            now["uid"], now["not_mine"]
        ));
    }
    Ok(format!(
        "{} entries unchanged, all of user {}",
        wanted["entries"].as_array().map_or(0, Vec::len),
        now["uid"]
    ))
}

/// Nothing of the move is left in the Hub's data directory: no neutral
/// form, no partial one, no note of the `podman` kind.
fn nothing_left(data: &Path, id: &str) -> Result<String, String> {
    let mut left = Vec::new();
    for path in [
        data.join("moving").join(id),
        data.join("moving").join(format!(".{id}.partial")),
        data.join("podman-moves").join(id),
    ] {
        if std::fs::symlink_metadata(&path).is_ok() {
            left.push(path.display().to_string());
        }
    }
    if left.is_empty() {
        Ok("no neutral form, partial form or note left".to_owned())
    } else {
        Err(format!("left: {}", left.join(", ")))
    }
}

/// A move that must fail at a step and leave the space on `source`, with
/// its tree as `wanted` (and the special entry `special`, removed after).
fn failed_move(
    hub: &Hub,
    to: &str,
    source: &str,
    special: &str,
    wanted: &serde_json::Value,
) -> Result<String, String> {
    let entry = match special {
        "fifo" => "a-pipe",
        "hardlink" => "second-name",
        _ => "a-socket",
    };
    ask(hub, "POST", &format!("/special/{special}"))?;
    let moved = move_to(hub, to);
    let said = moved.all();
    let failed = said.contains(&format!("{SPACE}: failed"));
    let named = said.contains(entry) || said.contains("hard link");
    let back = on(hub, source);
    let tree = same_tree(hub, wanted, &[entry]);
    ask(hub, "DELETE", &format!("/special/{special}"))?;
    let whole = same_tree(hub, wanted, &[]);
    match (failed && named, back, tree, whole) {
        (true, Ok(back), Ok(_), Ok(whole)) => Ok(format!(
            "the move to `{to}` failed, naming `{entry}`; the space is {back}; {whole}. The CLI \
             said: {said}"
        )),
        (ok, back, tree, whole) => Err(format!(
            "failed and named: {ok}; on the source: {back:?}; tree: {tree:?}; after the special \
             entry was removed: {whole:?}. The CLI said (status {}): {said}",
            moved.code
        )),
    }
}

#[test]
fn a_space_with_data_moves_from_systemd_to_podman_and_back_unchanged() {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    match can_run(missing(), skip.as_deref()) {
        Ok(true) => {}
        Ok(false) => return,
        Err(why) => panic!("{why}"),
    }
    let host = host_config();
    let owner = std::fs::metadata(&host.server.data_dir)
        .expect("the helper's data directory")
        .uid();
    let me = rustix::process::geteuid().as_raw();
    assert_eq!(
        me, owner,
        "this test runs as the Hub's user, the owner of the data directory (user id {owner})"
    );
    let data = host.server.data_dir.clone();
    let mut checks = Checks::default();

    // MOVE-SETUP: the space deployed on `sys`, its tree written.
    let mut hub = None;
    let mut wanted = serde_json::Value::Null;
    let mut id = String::new();
    checks.check("MOVE-SETUP", || {
        let h = serving_hub()?;
        let dir = project(&h, "fastapi", SPACE);
        std::fs::write(dir.join("main.py"), MAIN_PY).unwrap();
        let init = h.cli("admin", Some(&dir), &["init"], None);
        if init.code != 0 {
            return Err(format!("`openseat init` failed: {}", init.all()));
        }
        let deployed = h.cli("admin", Some(&dir), &["deploy"], None);
        if deployed.code != 0 {
            return Err(format!(
                "the deployment on `sys` failed: {} / the Hub's log: {}",
                deployed.all(),
                h.log()
            ));
        }
        let where_ = on(&h, "sys")?;
        wanted = ask(&h, "POST", "/fill")?;
        id = space_record(&h)["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let seen = format!("{where_}; tree written: {}", wanted["entries"]);
        hub = Some(h);
        Ok(seen)
    });
    let Some(hub) = hub else {
        for name in [
            "MOVE-FAIL-HANDOVER",
            "MOVE-FAIL-TAKE",
            "MOVE-TO-PODMAN",
            "MOVE-PODMAN-WRITES",
            "MOVE-FAIL-COUNT",
            "MOVE-TO-SYSTEMD",
            "MOVE-SYSTEMD-WRITES",
            "MOVE-NOTHING-LEFT",
        ] {
            checks.not_reached(name, "MOVE-SETUP failed");
        }
        panic!("the checks {:?} failed", checks.failed);
    };

    // MOVE-FAIL-HANDOVER: a pipe in the data; the helper refuses to hand it
    // over, and the undo starts the space on `sys` again.
    checks.check("MOVE-FAIL-HANDOVER", || {
        failed_move(&hub, "pod", "sys", "fifo", &wanted)
    });
    // MOVE-FAIL-TAKE: a second hard link; the helper hands it over, the
    // `podman` kind refuses to take it, and the undo gives it back to `sys`.
    checks.check("MOVE-FAIL-TAKE", || {
        failed_move(&hub, "pod", "sys", "hardlink", &wanted)
    });

    // MOVE-TO-PODMAN.
    let to_podman = checks.check("MOVE-TO-PODMAN", || {
        let moved = move_to(&hub, "pod");
        if moved.code != 0 || !moved.stdout.contains(&format!("{SPACE}: succeeded")) {
            return Err(format!(
                "the move did not succeed (status {}): {} / the Hub's log: {}",
                moved.code,
                moved.all(),
                hub.log()
            ));
        }
        let where_ = on(&hub, "pod")?;
        let version = active_version(&hub);
        if version["image"]["id"].as_str().is_none_or(str::is_empty) {
            return Err(format!("the version on `pod` has no image id: {version}"));
        }
        let same = same_tree(&hub, &wanted, &[])?;
        Ok(format!("{where_}; {same}"))
    });
    if to_podman {
        checks.check("MOVE-PODMAN-WRITES", || {
            let lines = ask(&hub, "POST", "/append")?;
            wanted = tree_without(&hub, &[])?;
            Ok(format!("the instance on `pod` wrote: {}", lines["lines"]))
        });
        // MOVE-FAIL-COUNT: a pipe in the data on `pod`: its count refuses
        // it before anything stops; the same instance goes on serving.
        checks.check("MOVE-FAIL-COUNT", || {
            let before = ask(&hub, "GET", "/")?;
            let result = failed_move(&hub, "sys", "pod", "fifo", &wanted)?;
            let after = ask(&hub, "GET", "/")?;
            if before["instance"] != after["instance"] {
                return Err(format!("the instance changed: {before} then {after}"));
            }
            Ok(result)
        });
        checks.check("MOVE-TO-SYSTEMD", || {
            let moved = move_to(&hub, "sys");
            if moved.code != 0 || !moved.stdout.contains(&format!("{SPACE}: succeeded")) {
                return Err(format!(
                    "the move back did not succeed (status {}): {} / the Hub's log: {}",
                    moved.code,
                    moved.all(),
                    hub.log()
                ));
            }
            let where_ = on(&hub, "sys")?;
            let version = active_version(&hub);
            if !version["image"].is_null() {
                return Err(format!(
                    "the version on `sys` names an image, which that kind does not have: {version}"
                ));
            }
            let same = same_tree(&hub, &wanted, &[])?;
            Ok(format!("{where_}; {same}"))
        });
        checks.check("MOVE-SYSTEMD-WRITES", || {
            let lines = ask(&hub, "POST", "/append")?;
            let n = lines["lines"].as_array().map_or(0, Vec::len);
            if n != 2 {
                return Err(format!(
                    "the log should hold the line written on `pod` and this one: {}",
                    lines["lines"]
                ));
            }
            Ok(format!(
                "the instance on `sys` read and wrote: {}",
                lines["lines"]
            ))
        });
    } else {
        for name in [
            "MOVE-PODMAN-WRITES",
            "MOVE-FAIL-COUNT",
            "MOVE-TO-SYSTEMD",
            "MOVE-SYSTEMD-WRITES",
        ] {
            checks.not_reached(name, "MOVE-TO-PODMAN failed");
        }
    }
    checks.check("MOVE-NOTHING-LEFT", || nothing_left(&data, &id));

    let deleted = hub.cli("admin", None, &["delete", "--space", SPACE, "--yes"], None);
    if deleted.code != 0 {
        println!("the space could not be deleted: {}", deleted.all());
    }
    if !checks.failed.is_empty() {
        println!("--- the Hub's log ---\n{}", hub.log());
        panic!("the checks {:?} failed", checks.failed);
    }
}

#[test]
fn without_both_backends_the_test_fails_unless_the_skip_is_asked_for_by_name() {
    assert!(can_run(None, None).unwrap());
    let why = can_run(Some("no helper".into()), None).unwrap_err();
    assert!(why.contains(SKIP_VARIABLE) && why.contains("MOVE"), "{why}");
    assert!(can_run(Some("no helper".into()), Some("0")).is_err());
    assert!(!can_run(Some("no helper".into()), Some("1")).unwrap());
}
