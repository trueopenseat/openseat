//! A real move between the two kinds that move spaces (piece 4.3-K, C78,
//! C142): a FastAPI space with data moves from a `systemd` backend to a
//! `podman` backend of the same Hub and back. The space's own instance
//! writes the data and reads it after each move: its files, their modes
//! and times, its links, an empty directory and a nested file are
//! unchanged, and every entry is the instance's own. Failures are made on
//! purpose in both directions: at the helper's hand-over (a pipe), at the
//! `podman` take (a second hard link, refused by name), at the `podman`
//! count (a pipe), at the `podman` hand-over past the count (a pipe the
//! instance makes as it stops), at the helper's take (a directory it did
//! not make), and after the take, when the deployment on the target fails
//! (`fail-at`) and the undo gives the data back, from `systemd` and from
//! `podman`. Each leaves the space on its source, serving, with its data.
//! The Hub is killed while the `podman` take is cut off (its note says
//! `take`) and started again; that take is repeated, then undone (C144(3)). After each move nothing of it is left: in the
//! Hub's data directory, on the `systemd` side, and on the `podman` side
//! (which only root can see: the script answers the test's questions).
//! Every move and every request has a bound of time.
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
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
const SPACE: &str = "moved-space";
/// The `podman` kind's socket directory, as its set-up makes it.
const PODMAN_SOCKET: &str = "/run/openseat-podman/podman.sock";

/// The application: it writes the tree a move must carry under
/// `OPENSEAT_DATA_DIR`, and shows what it sees there. A file `fail-at` in
/// the data directory that holds `host` or `container` makes the
/// application refuse to start on that side: a failure of the deployment
/// after the data was taken, made on purpose.
const MAIN_PY: &str = r##"import hashlib
import os
import socket
import stat

from fastapi import FastAPI, HTTPException


def where():
    if os.path.exists("/run/.containerenv") or os.environ.get("container"):
        return "container"
    try:
        with open("/proc/1/comm") as f:
            if f.read().strip() == "shim":
                return "container"
    except OSError:
        pass
    return "host"


_marker = os.path.join(os.environ.get("OPENSEAT_DATA_DIR", "/nonexistent"), "fail-at")
if os.path.exists(_marker):
    with open(_marker) as f:
        if f.read().strip() == where():
            raise RuntimeError("fail-at: this instance refuses to start on this side, as the test asked")

app = FastAPI()


@app.on_event("shutdown")
def at_stop():
    # `pipe-at-stop`: the instance makes a pipe in the data as it stops,
    # once. A count before the stop sees no pipe; the hand-over after it
    # does.
    marker = os.path.join(data(), "pipe-at-stop")
    if os.path.lexists(marker):
        os.unlink(marker)
        if not os.path.lexists(at("a-pipe")):
            os.mkfifo(at("a-pipe"), 0o600)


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
        "where": where(),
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
    # Times of a file, a directory and a link, set apart from now, so that
    # a move that does not carry them is seen.
    os.utime(at("private.txt"), (1500000000, 1500000000))
    os.utime(at("in-link"), (1500000100, 1500000100), follow_symlinks=False)
    os.utime(at("sub/deeper"), (1500000200, 1500000200))
    os.utime(at("empty"), (1500000300, 1500000300))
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
            when = int(st.st_mtime)
            if stat.S_ISLNK(st.st_mode):
                entries.append([rel, "link", 0, os.readlink(path), when])
            elif stat.S_ISDIR(st.st_mode):
                entries.append([rel, "dir", mode, "", when])
            elif stat.S_ISREG(st.st_mode):
                if st.st_size <= 4096:
                    with open(path) as f:
                        content = f.read()
                else:
                    digest = hashlib.sha256()
                    with open(path, "rb") as f:
                        for block in iter(lambda: f.read(1 << 20), b""):
                            digest.update(block)
                    content = "%d bytes, sha256 %s" % (st.st_size, digest.hexdigest())
                entries.append([rel, "file", mode, content, when])
            else:
                entries.append([rel, "other", mode, "", when])
    entries.sort()
    return {"entries": entries, "not_mine": others, "uid": me}


@app.post("/append")
def append():
    with open(at("log.txt"), "a") as f:
        f.write("written by %d\n" % os.getuid())
    with open(at("log.txt")) as f:
        return {"lines": f.read().splitlines()}


@app.post("/fail/{side}")
def fail(side: str):
    if side not in ("host", "container"):
        raise HTTPException(404)
    with open(at("fail-at"), "w") as f:
        f.write(side)
    return {"fail_at": side}


@app.delete("/fail")
def unfail():
    if os.path.lexists(at("fail-at")):
        os.unlink(at("fail-at"))
    return tree()


@app.post("/big/{mib}")
def big(mib: int):
    block = bytes(range(256)) * 4096
    with open(at("big.bin"), "wb") as f:
        for _ in range(mib):
            f.write(block)
    return {"bytes": os.path.getsize(at("big.bin"))}


@app.delete("/big")
def unbig():
    if os.path.lexists(at("big.bin")):
        os.unlink(at("big.bin"))
    return tree()


@app.post("/special/{kind}")
def special(kind: str):
    if kind == "fifo":
        os.mkfifo(at("a-pipe"), 0o600)
    elif kind == "hardlink":
        os.link(at("private.txt"), at("second-name"))
    elif kind == "fifo-at-stop":
        with open(at("pipe-at-stop"), "w") as f:
            f.write("a pipe is made as the instance stops\n")
    elif kind == "socket":
        s = socket.socket(socket.AF_UNIX)
        s.bind(at("a-socket"))
        s.close()
    else:
        raise HTTPException(404)
    return tree()


@app.delete("/special/{kind}")
def unspecial(kind: str):
    name = {
        "fifo": "a-pipe",
        "fifo-at-stop": "pipe-at-stop",
        "hardlink": "second-name",
        "socket": "a-socket",
    }.get(kind)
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
    if std::env::var_os("OPENSEAT_HOST_CONFIG").is_none() {
        return Some("OPENSEAT_HOST_CONFIG names no test configuration".to_owned());
    }
    let socket = common::host_helper_socket();
    if !socket.exists() {
        return Some(format!(
            "openseat-helper is not listening on {}",
            socket.display()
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

/// How long one move may take before the test gives up on it. The CLI
/// waits for the move's end; a move that hangs must not hang the run.
const MOVE_BOUND: Duration = Duration::from_secs(20 * 60);

/// How long a request of other kind to the CLI may take.
const CLI_BOUND: Duration = Duration::from_secs(5 * 60);

/// The size of the file that makes the take of MOVE-RESTART long enough
/// to stop the Hub in the middle of it, in MiB.
const BIG_MIB: u32 = 300;

/// The CLI as the administrator, in `cwd` when given, killed at `limit`:
/// what it printed, or why it was ended with what it had printed.
fn cli_within(
    hub: &Hub,
    cwd: Option<&Path>,
    args: &[&str],
    limit: Duration,
) -> Result<common::Ran, String> {
    let out = tempfile::tempdir().map_err(|e| format!("a directory for the CLI's output: {e}"))?;
    let (stdout, stderr) = (out.path().join("stdout"), out.path().join("stderr"));
    let file = |p: &Path| File::create(p).map_err(|e| format!("{}: {e}", p.display()));
    let mut command = common::cli_command(&hub.dir.path().join("cli").join("admin"), args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .stdin(Stdio::null())
        .stdout(file(&stdout)?)
        .stderr(file(&stderr)?);
    let mut child = command
        .spawn()
        .map_err(|e| format!("the CLI did not start: {e}"))?;
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(common::Ran {
                    code: status.code().unwrap_or(-1),
                    stdout: read(&stdout),
                    stderr: read(&stderr),
                });
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "`openseat {}` did not end within {} s and was killed; it printed: {} {}",
                    args.join(" "),
                    limit.as_secs(),
                    read(&stdout),
                    read(&stderr)
                ));
            }
            Err(e) => return Err(format!("the CLI could not be waited for: {e}")),
        }
    }
}

/// A move with the CLI, as an operator asks it: the CLI waits for its
/// end, here at most [`MOVE_BOUND`].
fn move_to(hub: &Hub, to: &str) -> Result<common::Ran, String> {
    cli_within(
        hub,
        None,
        &[
            "admin",
            "rebuild",
            SPACE,
            "--to-backend",
            to,
            "--allow-weaker",
        ],
        MOVE_BOUND,
    )
}

/// Where the space's instance runs, as it sees it: `host` or
/// `container`.
fn side(hub: &Hub) -> Result<String, String> {
    let root = ask(hub, "GET", "/")?;
    Ok(root["where"].as_str().unwrap_or_default().to_owned())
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
        "on `{backend}`, version {} (image {}), serving as user {} ({})",
        version["number"], version["image"], root["uid"], root["where"]
    ))
}

/// The tree is what it was, times to the second included, and every
/// entry is the instance's own.
fn same_tree(hub: &Hub, wanted: &serde_json::Value, leave_out: &[&str]) -> Result<String, String> {
    let now = tree_without(hub, leave_out)?;
    let mut wanted_entries = wanted["entries"].clone();
    if let Some(entries) = wanted_entries.as_array_mut() {
        entries.retain(|e| !leave_out.iter().any(|n| e[0] == *n));
    }
    if now["entries"] != wanted_entries {
        return Err(format!(
            "the tree differs. Before: {wanted_entries}. Now: {}",
            now["entries"]
        ));
    }
    if now["not_mine"].as_array().is_none_or(|l| !l.is_empty()) {
        return Err(format!(
            "entries not of the instance's user {}: {}",
            now["uid"], now["not_mine"]
        ));
    }
    Ok(format!(
        "{} entries unchanged with their modes and times, all of user {}",
        wanted_entries.as_array().map_or(0, Vec::len),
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
        Ok("the Hub's data directory holds no neutral form, partial form or note".to_owned())
    } else {
        Err(format!(
            "left in the Hub's data directory: {}",
            left.join(", ")
        ))
    }
}

/// The `systemd` side holds no data of the space: the helper's
/// `spaces/<id>/data` is gone.
fn systemd_side_empty(data: &Path, id: &str) -> Result<String, String> {
    let path = data.join("spaces").join(id).join("data");
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok("the `systemd` side holds no data of the space".to_owned())
        }
        Ok(_) => Err(format!("the `systemd` side still holds {}", path.display())),
        Err(e) => Err(format!(
            "the `systemd` side could not be looked at: {}: {e}",
            path.display()
        )),
    }
}

/// The `podman` side holds nothing of the space: no data directory, no
/// operation directory of a crossing, no maintenance container. Only root
/// can look there; the section MOVE of `tests/research/podman-43f.sh`
/// answers each question asked in the directory `OPENSEAT_MOVE_GATES`:
/// the test writes `look-<n>` with the space's id, the script writes
/// `seen-<n>`, `nothing` or what it found.
fn podman_side_empty(id: &str) -> Result<String, String> {
    static ASKED: AtomicUsize = AtomicUsize::new(0);
    let Some(gates) = std::env::var_os("OPENSEAT_MOVE_GATES").map(PathBuf::from) else {
        return Err(
            "OPENSEAT_MOVE_GATES is not set, so the `podman` side was not looked at; the section \
             MOVE of tests/research/podman-43f.sh sets it"
                .to_owned(),
        );
    };
    let n = ASKED.fetch_add(1, Ordering::SeqCst);
    let (draft, asked) = (
        gates.join(format!(".look-{n}")),
        gates.join(format!("look-{n}")),
    );
    std::fs::write(&draft, id)
        .and_then(|()| std::fs::rename(&draft, &asked))
        .map_err(|e| format!("{}: {e}", asked.display()))?;
    let seen = gates.join(format!("seen-{n}"));
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Ok(text) = std::fs::read_to_string(&seen) {
            return match text.trim() {
                "nothing" => Ok("the `podman` side holds no data directory, operation \
                                 directory or maintenance container of the space"
                    .to_owned()),
                found => Err(format!("the `podman` side holds: {found}")),
            };
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the script did not answer {} within 120 s",
                asked.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Nothing of a move is left: not in the Hub's data directory, and not
/// on the side that is not `backend`'s, where the space is.
fn left_nowhere(data: &Path, id: &str, backend: &str) -> Result<String, String> {
    let hub = nothing_left(data, id);
    let other = if backend == "sys" {
        podman_side_empty(id)
    } else {
        systemd_side_empty(data, id)
    };
    match (hub, other) {
        (Ok(hub), Ok(other)) => Ok(format!("{hub}; {other}")),
        (hub, other) => Err(format!("{}; {}", either(hub), either(other))),
    }
}

fn either(result: Result<String, String>) -> String {
    result.unwrap_or_else(|e| e)
}

/// A move that must fail at a step and leave the space on `source`, with
/// its tree as `wanted` (and the special entry `special`, removed after),
/// and nothing of the move anywhere. The CLI's output must name the entry
/// the move refused.
fn failed_move(
    hub: &Hub,
    (data, id): (&Path, &str),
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
    let moved = move_to(hub, to)?;
    let said = moved.all();
    let failed = said.contains(&format!("{SPACE}: failed"));
    // A file with two names is refused by the name that the walk meets first,
    // which is the order of the directory: either is right.
    let named = match special {
        "hardlink" => [entry, "private.txt"]
            .iter()
            .any(|name| said.contains(&format!("`{name}` has more than one hard link"))),
        _ => said.contains(entry),
    };
    let back = on(hub, source);
    let tree = same_tree(hub, wanted, &[entry]);
    ask(hub, "DELETE", &format!("/special/{special}"))?;
    let whole = same_tree(hub, wanted, &[]);
    let left = left_nowhere(data, id, source);
    match (failed && named, back, tree, whole, left) {
        (true, Ok(back), Ok(_), Ok(whole), Ok(left)) => Ok(format!(
            "the move to `{to}` failed, naming `{entry}`; the space is {back}; {whole}; {left}. \
             The CLI said: {said}"
        )),
        (ok, back, tree, whole, left) => Err(format!(
            "failed and named `{entry}`: {ok}; on the source: {back:?}; tree: {tree:?}; after the \
             special entry was removed: {whole:?}; left: {left:?}. The CLI said (status {}): \
             {said}",
            moved.code
        )),
    }
}

/// A move whose deployment on `to` fails after the data was taken: the
/// application refuses to start on the side `at` (`fail-at`). The undo
/// gives the data back, and the space serves on `source` with its tree;
/// nothing of the move is left anywhere.
fn failed_deployment(
    hub: &Hub,
    (data, id): (&Path, &str),
    to: &str,
    source: &str,
    at: &str,
    wanted: &serde_json::Value,
) -> Result<String, String> {
    ask(hub, "POST", &format!("/fail/{at}"))?;
    let moved = move_to(hub, to)?;
    let said = moved.all();
    let failed = said.contains(&format!("{SPACE}: failed"));
    let back = on(hub, source);
    let tree = same_tree(hub, wanted, &["fail-at"]);
    ask(hub, "DELETE", "/fail")?;
    let whole = same_tree(hub, wanted, &[]);
    let left = left_nowhere(data, id, source);
    match (failed, back, tree, whole, left) {
        (true, Ok(back), Ok(_), Ok(whole), Ok(left)) => Ok(format!(
            "the deployment on `{to}` failed as asked (`fail-at` says {at}); the data was given \
             back and the space is {back}; {whole}; {left}. The CLI said: {said}"
        )),
        (failed, back, tree, whole, left) => Err(format!(
            "failed: {failed}; on the source: {back:?}; tree: {tree:?}; after `fail-at` was \
             removed: {whole:?}; left: {left:?}. The CLI said (status {}): {said} / the Hub's \
             log: {}",
            moved.code,
            hub.log()
        )),
    }
}

/// The rebuild `path`, as the API shows it.
fn rebuild(hub: &Hub, path: &str) -> serde_json::Value {
    let reply = hub.api("GET", path, Some(&hub.token("admin")), None);
    if reply.status == 200 {
        reply.json()
    } else {
        serde_json::json!({"status": reply.status, "body": reply.text()})
    }
}

/// Starts a move of the space to `to` through the API, as `admin
/// rebuild` does; the path of its rebuild.
fn start_move(hub: &Hub, to: &str) -> Result<String, String> {
    let body = serde_json::json!({
        "spaces": [SPACE],
        "to_backend": to,
        "allow_weaker": true,
    })
    .to_string();
    let started = hub.api(
        "POST",
        "/api/v1/admin/rebuilds",
        Some(&hub.token("admin")),
        Some(&body),
    );
    if started.status != 202 {
        return Err(format!(
            "the move was not started: {} {}",
            started.status,
            started.text()
        ));
    }
    let id = started.json()["id"].as_str().unwrap_or_default().to_owned();
    Ok(format!("/api/v1/admin/rebuilds/{id}"))
}

/// Whether the rebuild `now` has ended for its space: the rebuild runs
/// no more, and the space's row is neither waiting nor deploying and has
/// no phase of a move.
fn move_ended(now: &serde_json::Value) -> bool {
    let space = &now["spaces"][0];
    let state = space["state"].as_str().unwrap_or_default();
    now["state"] != "running"
        && !matches!(state, "waiting" | "deploying")
        && space["phase"].is_null()
}

/// The rebuild `path`, asked every `every` until its space's move has
/// ended ([`move_ended`]), at most [`MOVE_BOUND`]; `look` sees each state
/// on the way, and ends the wait with its error.
fn until_moved(
    hub: &Hub,
    path: &str,
    every: Duration,
    mut look: impl FnMut(&serde_json::Value) -> Result<(), String>,
) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + MOVE_BOUND;
    loop {
        let now = rebuild(hub, path);
        look(&now)?;
        if move_ended(&now) {
            return Ok(now);
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the move did not end within {} s: {now} / the Hub's log: {}",
                MOVE_BOUND.as_secs(),
                hub.log()
            ));
        }
        std::thread::sleep(every);
    }
}

/// The word of the `podman` kind's note of the space's move, if there is
/// a note.
fn note_of(data: &Path, id: &str) -> Option<String> {
    std::fs::read_to_string(data.join("podman-moves").join(id))
        .ok()
        .map(|word| word.trim().to_owned())
}

/// Whether `path` is there (a link not followed).
fn there(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// MOVE-FAIL-HANDOVER-PODMAN: a failure of the `podman` kind's own
/// hand-over, past the count (C144(3)). The instance makes a pipe in the
/// data as it stops (`pipe-at-stop`): the count before the stop finds
/// nothing to refuse, the hand-over of the stopped space refuses the pipe
/// by name, and the undo starts the space on `pod` again, a new instance.
fn failed_hand_over_podman(
    hub: &Hub,
    (data, id): (&Path, &str),
    wanted: &serde_json::Value,
) -> Result<String, String> {
    let before = ask(hub, "GET", "/")?;
    ask(hub, "POST", "/special/fifo-at-stop")?;
    let moved = move_to(hub, "sys")?;
    let said = moved.all();
    let failed = said.contains(&format!("{SPACE}: failed"));
    let named = said.contains("a-pipe");
    let back = on(hub, "pod");
    let after = ask(hub, "GET", "/")?;
    let stopped = before["instance"] != after["instance"];
    let made = tree_without(hub, &[])?["entries"]
        .as_array()
        .is_some_and(|e| e.iter().any(|e| e[0] == "a-pipe"));
    let tree = same_tree(hub, wanted, &["a-pipe"]);
    ask(hub, "DELETE", "/special/fifo")?;
    ask(hub, "DELETE", "/special/fifo-at-stop")?;
    let whole = same_tree(hub, wanted, &[]);
    let left = left_nowhere(data, id, "pod");
    match (failed && named && stopped && made, back, tree, whole, left) {
        (true, Ok(back), Ok(_), Ok(whole), Ok(left)) => Ok(format!(
            "the count passed, the instance made `a-pipe` as it stopped, and the hand-over of \
             `pod` refused it by name; the space is {back}, a new instance; {whole}; {left}. \
             The CLI said: {said}"
        )),
        (_, back, tree, whole, left) => Err(format!(
            "failed: {failed}; named `a-pipe`: {named}; the instance stopped: {stopped}; the pipe \
             made at the stop: {made}; on the source: {back:?}; tree: {tree:?}; after the pipe \
             was removed: {whole:?}; left: {left:?}. The CLI said (status {}): {said} / the \
             Hub's log: {}",
            moved.code,
            hub.log()
        )),
    }
}

/// MOVE-FAIL-TAKE-SYSTEMD: a failure of the helper's take (C144(3)). The
/// test, as the Hub's user, makes the space's directory under `spaces/`
/// on the `systemd` side, which the helper refuses because it did not
/// make it. `pod` hands the data over (its neutral form is seen), the
/// helper refuses to take it, and the undo gives it back to `pod`. The
/// helper refuses its hand-over of the undo too while the directory is
/// there; once the undo has tried, the test removes it, as an operator
/// would, and the Hub's next try ends the undo.
fn failed_take_systemd(
    hub: &Hub,
    (data, id): (&Path, &str),
    wanted: &serde_json::Value,
) -> Result<String, String> {
    let home = data.join("spaces").join(id);
    let neutral = data.join("moving").join(id);
    std::fs::create_dir(&home).map_err(|e| format!("{}: {e}", home.display()))?;
    let path = match start_move(hub, "sys") {
        Ok(path) => path,
        Err(e) => {
            let _ = std::fs::remove_dir(&home);
            return Err(e);
        }
    };
    let (mut phases, mut saw_neutral, mut removed) = (Vec::<String>::new(), false, None);
    let done = until_moved(hub, &path, Duration::from_millis(20), |now| {
        let space = &now["spaces"][0];
        if let Some(phase) = space["phase"].as_str()
            && phases.last().is_none_or(|p| p != phase)
        {
            phases.push(phase.to_owned());
        }
        saw_neutral |= there(&neutral);
        let reason = space["reason"].as_str().unwrap_or_default();
        let undoing = matches!(space["phase"].as_str(), Some("giving_back" | "given_back"));
        if removed.is_none() && (undoing || reason.contains("tried")) {
            std::fs::remove_dir(&home).map_err(|e| format!("{}: {e}", home.display()))?;
            removed = Some(format!(
                "phase {}, the rebuild saying \"{}\"",
                space["phase"],
                one_line(reason)
            ));
        }
        Ok(())
    });
    if removed.is_none() {
        let _ = std::fs::remove_dir(&home);
    }
    let done = done?;
    let log = hub.log();
    let said = format!("{done}");
    // The neutral form is there only once `pod`'s hand-over has ended;
    // the refusal is the helper's own words.
    let by_helper =
        said.contains("not made by the helper") || log.contains("not made by the helper");
    let back = on(hub, "pod");
    let tree = same_tree(hub, wanted, &[]);
    let left = left_nowhere(data, id, "pod");
    match (saw_neutral && by_helper, back, tree, left) {
        (true, Ok(back), Ok(tree), Ok(left)) => Ok(format!(
            "`pod` handed the data over (phases {phases:?}), the helper refused to take it; the \
             test removed the directory it had made at {}; the space is {back}; {tree}; {left}. \
             The rebuild: {}",
            removed.unwrap_or_else(|| "the end of the move".to_owned()),
            done["spaces"][0]
        )),
        (_, back, tree, left) => Err(format!(
            "the neutral form seen: {saw_neutral}; refused by the helper's take: {by_helper} \
             (phases {phases:?}); on the source: {back:?}; tree: {tree:?}; left: {left:?}. The \
             rebuild: {done} / the Hub's log: {log}"
        )),
    }
}

/// MOVE-RESTART (C144(3)): a move from `sys` to `pod` with a large file,
/// started through the API. The Hub is killed while `pod`'s take is cut
/// off at a named phase: its note says `take` (the take began) and the
/// neutral form is still there; after the kill the note still says
/// `take`, so the take did not end in this process. The restarted Hub
/// repeats exactly that take to its end (its log says so for the space),
/// then undoes the move, since neither the space's record nor its active
/// version names `pod`. The space serves on `sys` with its whole tree,
/// and nothing of the move is left anywhere.
fn restart_mid_move(hub: &mut Hub, data: &Path, id: &str) -> Result<String, String> {
    let wrote = ask(hub, "POST", &format!("/big/{BIG_MIB}"))?;
    let wanted = tree_without(hub, &[])?;
    let path = start_move(hub, "pod")?;
    let neutral = data.join("moving").join(id);
    let deadline = Instant::now() + MOVE_BOUND;
    let mut asked = Instant::now();
    let mut words = Vec::<String>::new();
    loop {
        let word = note_of(data, id);
        if let Some(word) = &word
            && words.last() != Some(word)
        {
            words.push(word.clone());
        }
        if word.as_deref() == Some("take") && there(&neutral) {
            break;
        }
        if asked.elapsed() > Duration::from_millis(200) {
            let now = rebuild(hub, &path);
            if move_ended(&now) {
                return Err(format!(
                    "the move ended before `pod`'s take could be cut off (notes seen: {words:?}): \
                     {now}"
                ));
            }
            asked = Instant::now();
        }
        if Instant::now() > deadline {
            return Err(format!(
                "`pod`'s take did not begin within {} s (notes seen: {words:?})",
                MOVE_BOUND.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    hub.kill();
    let cut = (note_of(data, id), there(&neutral));
    if cut != (Some("take".to_owned()), true) {
        return Err(format!(
            "the kill came after the take ended: the note says {:?} and the neutral form is \
             there: {}",
            cut.0, cut.1
        ));
    }
    let before = hub.log().len();
    hub.start();
    let done = until_moved(hub, &path, Duration::from_millis(500), |_| Ok(()))?;
    let log = hub.log();
    let since = log.get(before..).unwrap_or_default();
    let repeated = since.lines().any(|line| {
        line.contains(id)
            && line.contains("the take this process did not see end was repeated to its end")
    });
    let ended = space_record(hub)["backend"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let result = if ended == "sys" {
        on(hub, "sys")
            .and_then(|where_| Ok((where_, same_tree(hub, &wanted, &[])?)))
            .and_then(|(where_, same)| Ok((where_, same, left_nowhere(data, id, "sys")?)))
    } else {
        Err(format!("the space is on `{ended}`, not back on `sys`"))
    };
    let removed = ask(hub, "DELETE", "/big");
    match (repeated, result, removed) {
        (true, Ok((where_, same, left)), Ok(_)) => Ok(format!(
            "the Hub was killed with the note `take` and the neutral form there (notes seen: \
             {words:?}); the restarted Hub repeated the take to its end and undid the move ({}, \
             {}): the space is {where_}; {same}, a file of {} bytes among them; {left}",
            done["spaces"][0]["state"], done["spaces"][0]["reason"], wrote["bytes"]
        )),
        (repeated, result, removed) => Err(format!(
            "killed with the note `take`; the restarted Hub said the take was repeated: \
             {repeated}; the move ended: {done}; after it: {result:?}; the large file removed: \
             {:?} / the Hub's log since the restart: {since}",
            removed.map(|_| ())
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
    let mut host_side = String::new();
    checks.check("MOVE-SETUP", || {
        let h = serving_hub()?;
        let dir = project(&h, "fastapi", SPACE);
        std::fs::write(dir.join("main.py"), MAIN_PY).unwrap();
        let init = h.cli("admin", Some(&dir), &["init"], None);
        if init.code != 0 {
            return Err(format!("`openseat init` failed: {}", init.all()));
        }
        match cli_within(&h, Some(&dir), &["deploy"], MOVE_BOUND) {
            Ok(d) if d.code == 0 => {}
            Ok(d) => {
                return Err(format!(
                    "the deployment on `sys` failed: {} / the Hub's log: {}",
                    d.all(),
                    h.log()
                ));
            }
            Err(e) => return Err(format!("{e} / the Hub's log: {}", h.log())),
        }
        let where_ = on(&h, "sys")?;
        host_side = side(&h)?;
        wanted = ask(&h, "POST", "/fill")?;
        id = space_record(&h)["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        // For the script: the space whose remains it removes after a
        // failed run.
        println!("F43-INFO|space|{id}");
        let seen = format!("{where_}; tree written: {}", wanted["entries"]);
        hub = Some(h);
        Ok(seen)
    });
    let Some(mut hub) = hub else {
        for name in LATER {
            checks.not_reached(name, "MOVE-SETUP failed");
        }
        panic!("the checks {:?} failed", checks.failed);
    };
    let at = (data.as_path(), id.as_str());

    // MOVE-FAIL-HANDOVER: a pipe in the data; the helper refuses to hand it
    // over, and the undo starts the space on `sys` again.
    checks.check("MOVE-FAIL-HANDOVER", || {
        failed_move(&hub, at, "pod", "sys", "fifo", &wanted)
    });
    // MOVE-FAIL-TAKE: a second hard link; the helper hands it over, the
    // `podman` kind refuses to take it by name, and the undo gives it back
    // to `sys`.
    checks.check("MOVE-FAIL-TAKE", || {
        failed_move(&hub, at, "pod", "sys", "hardlink", &wanted)
    });

    // MOVE-TO-PODMAN.
    let mut container_side = String::new();
    let to_podman = checks.check("MOVE-TO-PODMAN", || {
        let moved = move_to(&hub, "pod")?;
        if moved.code != 0 || !moved.stdout.contains(&format!("{SPACE}: succeeded")) {
            return Err(format!(
                "the move did not succeed (status {}): {} / the Hub's log: {}",
                moved.code,
                moved.all(),
                hub.log()
            ));
        }
        let where_ = on(&hub, "pod")?;
        container_side = side(&hub)?;
        let version = active_version(&hub);
        if version["image"]["id"].as_str().is_none_or(str::is_empty) {
            return Err(format!("the version on `pod` has no image id: {version}"));
        }
        let same = same_tree(&hub, &wanted, &[])?;
        let left = left_nowhere(&data, &id, "pod")?;
        Ok(format!("{where_}; {same}; {left}"))
    });
    // The failures of deployments need the application to tell the sides
    // apart.
    let sides = if host_side == "host" && container_side == "container" {
        Ok(())
    } else {
        Err(format!(
            "the application cannot tell the sides apart: on `sys` it says `{host_side}`, on \
             `pod` `{container_side}`"
        ))
    };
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
            let result = failed_move(&hub, at, "sys", "pod", "fifo", &wanted)?;
            let after = ask(&hub, "GET", "/")?;
            if before["instance"] != after["instance"] {
                return Err(format!("the instance changed: {before} then {after}"));
            }
            Ok(result)
        });
        // MOVE-FAIL-HANDOVER-PODMAN: past the count, the `podman` kind's
        // own hand-over refuses; the undo starts the space on `pod` again.
        checks.check("MOVE-FAIL-HANDOVER-PODMAN", || {
            failed_hand_over_podman(&hub, at, &wanted)
        });
        // MOVE-FAIL-TAKE-SYSTEMD: the helper refuses its take; the undo
        // gives the data back to `pod`.
        checks.check("MOVE-FAIL-TAKE-SYSTEMD", || {
            failed_take_systemd(&hub, at, &wanted)
        });
        // MOVE-FAIL-DEPLOY-SYSTEMD: the helper takes the data, the
        // deployment on `sys` fails; the undo hands it over again and
        // `pod` takes it back.
        checks.check("MOVE-FAIL-DEPLOY-SYSTEMD", || {
            sides.clone()?;
            failed_deployment(&hub, at, "sys", "pod", "host", &wanted)
        });
        checks.check("MOVE-TO-SYSTEMD", || {
            let moved = move_to(&hub, "sys")?;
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
            let left = left_nowhere(&data, &id, "sys")?;
            Ok(format!("{where_}; {same}; {left}"))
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
            wanted = tree_without(&hub, &[])?;
            Ok(format!(
                "the instance on `sys` read and wrote: {}",
                lines["lines"]
            ))
        });
        // MOVE-FAIL-DEPLOY-PODMAN: `pod` takes the data, the deployment
        // there fails; the undo is the `podman` kind's hand-over (its
        // give-back) and the helper's take.
        checks.check("MOVE-FAIL-DEPLOY-PODMAN", || {
            sides.clone()?;
            failed_deployment(&hub, at, "pod", "sys", "container", &wanted)
        });
        // MOVE-RESTART: the Hub killed while `pod`'s take is cut off, and
        // started again; that take is repeated, then the move undone.
        checks.check("MOVE-RESTART", || restart_mid_move(&mut hub, &data, &id));
    } else {
        for name in &LATER[3..12] {
            checks.not_reached(name, "MOVE-TO-PODMAN failed");
        }
    }
    checks.check("MOVE-NOTHING-LEFT", || nothing_left(&data, &id));

    match cli_within(
        &hub,
        None,
        &["delete", "--space", SPACE, "--yes"],
        CLI_BOUND,
    ) {
        Ok(deleted) if deleted.code == 0 => {}
        Ok(deleted) => println!("the space could not be deleted: {}", deleted.all()),
        Err(e) => println!("the space could not be deleted: {e}"),
    }
    if !checks.failed.is_empty() {
        println!("--- the Hub's log ---\n{}", hub.log());
        panic!("the checks {:?} failed", checks.failed);
    }
}

/// The checks after MOVE-SETUP, in order; from the fourth on they need
/// MOVE-TO-PODMAN. MOVE-NOTHING-LEFT runs in any case.
const LATER: [&str; 13] = [
    "MOVE-FAIL-HANDOVER",
    "MOVE-FAIL-TAKE",
    "MOVE-TO-PODMAN",
    "MOVE-PODMAN-WRITES",
    "MOVE-FAIL-COUNT",
    "MOVE-FAIL-HANDOVER-PODMAN",
    "MOVE-FAIL-TAKE-SYSTEMD",
    "MOVE-FAIL-DEPLOY-SYSTEMD",
    "MOVE-TO-SYSTEMD",
    "MOVE-SYSTEMD-WRITES",
    "MOVE-FAIL-DEPLOY-PODMAN",
    "MOVE-RESTART",
    "MOVE-NOTHING-LEFT",
];

#[test]
fn without_both_backends_the_test_fails_unless_the_skip_is_asked_for_by_name() {
    assert!(can_run(None, None).unwrap());
    let why = can_run(Some("no helper".into()), None).unwrap_err();
    assert!(why.contains(SKIP_VARIABLE) && why.contains("MOVE"), "{why}");
    assert!(can_run(Some("no helper".into()), Some("0")).is_err());
    assert!(!can_run(Some("no helper".into()), Some("1")).unwrap());
}

/// GX4: a volume belongs to the backend that made it. A space on `sys` does
/// not get one of `pod`, and a space on `pod` that mounts one does not move
/// to `sys`; both refusals are `volume.backend_mismatch`. Jobs of bash only,
/// so nothing is fetched from a package index.
#[test]
fn a_volume_of_podman_is_refused_to_a_space_on_systemd() {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    match can_run(missing(), skip.as_deref()) {
        Ok(true) => {}
        Ok(false) => return,
        Err(why) => panic!("{why}"),
    }
    let mut checks = Checks::default();
    checks.check("MOVE-VOLUME", || {
        let hub = serving_hub()?;
        let cli = |dir: Option<&Path>, line: &str| {
            let args: Vec<&str> = line.split_whitespace().collect();
            cli_within(&hub, dir, &args, MOVE_BOUND)
        };
        let done = |dir: Option<&Path>, line: &str| match cli(dir, line)? {
            ran if ran.code == 0 => Ok(ran.stdout),
            ran => Err(format!(
                "`{line}`: {} / the Hub's log: {}",
                ran.all(),
                hub.log()
            )),
        };
        let refused = |line: &str, names: [&str; 2]| {
            let ran = cli(None, line)?;
            let right = ran.code != 0
                && ran.stderr.contains("volume.backend_mismatch")
                && names.iter().all(|name| ran.stderr.contains(name));
            if right {
                Ok(ran.stderr)
            } else {
                Err(format!("`{line}` ended with {}: {}", ran.code, ran.all()))
            }
        };
        done(None, "galaxy create moves --owner admin")?;
        done(None, "admin galaxies bounds moves --volume-quota 1GiB")?;
        done(
            None,
            "galaxy volume create moves shared --size 50MiB --kind podman --backend pod",
        )?;
        for (space, backend) in [("on-sys", "sys"), ("on-pod", "pod")] {
            let dir = hub.dir.path().join("projects").join(space);
            std::fs::create_dir_all(&dir).unwrap();
            let file = format!(
                "schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"script-bash\"\n\n\
                 [backend]\nname = \"{backend}\"\n"
            );
            std::fs::write(dir.join("openseat.toml"), file).unwrap();
            let script = "set -eu\ncd \"$OPENSEAT_VOLUME_SHARED\"\necho rows > rows\ncat rows\n";
            std::fs::write(dir.join("main.sh"), script).unwrap();
            done(Some(&dir), "deploy --galaxy moves")?;
        }
        let mount = refused(
            "galaxy volume mount moves shared on-sys --read-only",
            ["`pod`", "`sys`"],
        )?;
        done(None, "galaxy volume mount moves shared on-pod")?;
        let ran = done(None, "run on-pod --follow")?;
        if !ran.contains("rows") {
            return Err(format!("the job on `pod` did not use the volume: {ran}"));
        }
        let moved = refused(
            "admin rebuild on-pod --to-backend sys --allow-weaker",
            ["`on-pod`", "`shared`"],
        )?;
        done(None, "galaxy volume unmount moves shared on-pod")?;
        for space in ["on-sys", "on-pod"] {
            done(None, &format!("delete --space {space} --yes"))?;
        }
        done(None, "galaxy volume delete moves shared --yes")?;
        Ok(format!("the mount: {mount} / the move: {moved}"))
    });
    assert!(checks.failed.is_empty(), "failed: {:?}", checks.failed);
}
