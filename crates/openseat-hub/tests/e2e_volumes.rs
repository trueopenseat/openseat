//! The volumes of a galaxy for real (galaxies design, G-4 and CUJ-GX1): the
//! `openseat-hub` binary, the `openseat` CLI, applications and jobs that
//! read and write what they share.
//!
//! Part of the neutral suite. On `process`, the default, the programs find
//! a volume by its variable and nothing is kept apart (DL-23). With
//! `OPENSEAT_TEST_BACKEND=systemd` (`scripts/host-tests.sh e2e_volumes`)
//! each space is a user of its own on a real systemd with the real helper,
//! and the tests also ask for what only that kind promises: the mount below
//! `/mnt`, read-only for who mounts it so, and closed to every other space.
//!
//! With `OPENSEAT_TEST_BACKEND=podman` (`scripts/podman-tests.sh NEUTRAL`)
//! each space has containers of its own, and the tests ask for the same.
//!
//! What needs root, such as a hard quota and the start after a reboot, is in
//! `host_systemd.rs` of `openseat-helper`.
//!
//! The applications need uv, Python and a network that reaches the package
//! index.

mod common;

use common::{ADMIN_PASSWORD, Hub, Ran, TestBackend, test_backend};
use openseat_types::config::{BackendConfig, BackendKind};
use serde_json::Value;
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

/// How long an application may take to answer [`World::ask`].
const ANSWER: Duration = Duration::from_secs(330);

/// An application that does what the test asks: `/?sh=` runs a command of
/// bash, and `/?py=` runs Python in the application's own process. A command
/// that takes too long is named in the answer. The limit leaves a search of
/// all of `/`, on a host whose `/usr` is large and not in memory yet, its
/// time; the Hub's `request_timeout` of five minutes is longer.
const PROBE: &str = r#"import contextlib, io, os, subprocess
from fastapi import FastAPI, HTTPException

app = FastAPI()
LIMIT = 240


@app.get("/")
def root(sh: str = "", py: str = ""):
    said = io.StringIO()
    code = 0
    if sh:
        try:
            done = subprocess.run(["bash", "-c", sh], capture_output=True, text=True, timeout=LIMIT)
        except subprocess.TimeoutExpired:
            raise HTTPException(504, f"the command did not end in {LIMIT} s")
        said.write(done.stdout + done.stderr)
        code = done.returncode
    if py:
        with contextlib.redirect_stdout(said):
            exec(py, {})
    return {"said": said.getvalue(), "code": code, "instance": os.environ["OPENSEAT_INSTANCE"]}
"#;

/// Tries every call that changes the project of a file, on a file and a
/// directory of its own in the volume, and prints what each answered.
const PROJECT: &str = r#"
import ctypes, os, struct
libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
def tried(name, call):
    ctypes.set_errno(0)
    print(name, "done" if call() == 0 else ctypes.get_errno(), flush=True)
volume = os.environ["OPENSEAT_VOLUME_SHARED"]
name = f"{volume}/project-{os.getpid()}"
os.mkdir(name)
open(name + "/file", "w").close()
for path in (name, name + "/file"):
    fd = os.open(path, os.O_RDONLY)
    area = ctypes.create_string_buffer(struct.pack("5I8x", 0, 0, 0, 12345, 0), 28)
    tried("fssetxattr", lambda: libc.ioctl(fd, ctypes.c_ulong(0x401C5820), area))
    tried("setflags", lambda: libc.ioctl(fd, ctypes.c_ulong(0x40086602), ctypes.byref(ctypes.c_long(0))))
    attributes = ctypes.create_string_buffer(struct.pack("Q4I", 0, 0, 0, 12345, 0), 24)
    tried("file_setattr", lambda: libc.syscall(
        ctypes.c_long(469), ctypes.c_int(-100), path.encode(), attributes, ctypes.c_size_t(24), ctypes.c_int(0)))
"#;

fn on_systemd() -> bool {
    test_backend() == TestBackend::Systemd
}

/// Whether the kind keeps the spaces apart: each is a user of its own, and
/// a volume is a mount below `/mnt`.
fn confined() -> bool {
    test_backend() != TestBackend::Process
}

/// The kind of the backend, as `openseat galaxy volume create` takes it.
fn kind() -> &'static str {
    match test_backend() {
        TestBackend::Process => "process",
        TestBackend::Systemd => "systemd",
        TestBackend::Podman => "podman",
    }
}

/// The name of the entry of the kind `podman`, whose volumes are its own.
fn podman_entry() -> String {
    let of_podman = |b: &BackendConfig| b.kind == BackendKind::Podman;
    let mut backends = common::host_config().backends.into_iter();
    let entry = backends.find(of_podman);
    entry.expect("an entry of the kind `podman`").name
}

/// The directory of this kind's volumes on the host.
fn kept_in() -> PathBuf {
    let volumes = common::host_config().volumes_dir().join(kind());
    match test_backend() {
        TestBackend::Podman => volumes.join(podman_entry()),
        _ => volumes,
    }
}

/// A started Hub with volumes whose quota is only measured, and its
/// administrator, who does everything here.
struct World {
    hub: Hub,
}

impl World {
    fn new() -> World {
        let mut hub = Hub::new();
        let config = std::fs::read_to_string(hub.config_path()).unwrap();
        // The configuration of a `podman` host names its volumes' directory.
        let mut table: toml::Table = config.parse().unwrap();
        let storage = table.entry("storage").or_insert(toml::Table::new().into());
        let storage = storage.as_table_mut().unwrap();
        storage.insert("measured_quotas".into(), true.into());
        let mut config = toml::to_string(&table).unwrap();
        if on_systemd() {
            let [first, last] = common::host_config()
                .isolation
                .volume_gids
                .expect("the helper of the host tests has groups for volumes");
            config = config.replacen(
                "[isolation]\n",
                &format!("[isolation]\nvolume_gids = [{first}, {last}]\n"),
                1,
            );
            assert!(config.contains("volume_gids"), "{config}");
        }
        std::fs::write(hub.config_path(), config).unwrap();
        let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
        hub.start();
        hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
            .ok();
        World { hub }
    }

    fn run(&self, line: &str) -> Ran {
        let args: Vec<&str> = line.split_whitespace().collect();
        self.hub.cli("admin", None, &args, None)
    }

    fn done(&self, line: &str) -> String {
        let ran = self.run(line);
        assert_eq!(ran.code, 0, "{line}: {}\n{}", ran.all(), self.hub.log());
        ran.stdout
    }

    fn data(&self, line: &str) -> Value {
        serde_json::from_str(&self.done(&format!("--json {line}"))).unwrap()
    }

    fn refused(&self, line: &str, code: &str) {
        let ran = self.run(line);
        assert_ne!(ran.code, 0, "{line}: {}", ran.all());
        assert!(ran.stderr.contains(code), "{line}: {}", ran.all());
    }

    /// A galaxy with the volume `shared`.
    fn galaxy(&self, name: &str) {
        self.done(&format!("galaxy create {name} --owner admin"));
        self.done(&format!("admin galaxies bounds {name} --volume-quota 1GiB"));
        let backend = match test_backend() {
            TestBackend::Podman => format!(" --backend {}", podman_entry()),
            _ => String::new(),
        };
        self.done(&format!(
            "galaxy volume create {name} shared --size 50MiB --kind {}{backend}",
            kind()
        ));
    }

    fn deploy(&self, dir: &std::path::Path, galaxy: Option<&str>) {
        let mut args = vec!["deploy"];
        if let Some(galaxy) = galaxy {
            args.extend(["--galaxy", galaxy]);
        }
        let ran = self.hub.cli("admin", Some(dir), &args, None);
        assert_eq!(ran.code, 0, "{}\n{}", ran.all(), self.hub.log());
    }

    /// Deploys an application that answers [`World::ask`].
    fn application(&self, name: &str, galaxy: Option<&str>) -> PathBuf {
        let dir = common::project(&self.hub, "fastapi", name);
        let file =
            format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"fastapi\"\n");
        std::fs::write(dir.join("openseat.toml"), file).unwrap();
        std::fs::write(dir.join("main.py"), PROBE).unwrap();
        self.deploy(&dir, galaxy);
        dir
    }

    /// Deploys a job that runs `script`.
    fn job(&self, name: &str, galaxy: Option<&str>, script: &str) {
        let dir = self.hub.dir.path().join("projects").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let file =
            format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n");
        std::fs::write(dir.join("openseat.toml"), file).unwrap();
        std::fs::write(dir.join("main.sh"), script).unwrap();
        self.deploy(&dir, galaxy);
    }

    /// Runs the job of `space` to its end and gives what it printed.
    fn run_job(&self, space: &str) -> String {
        self.done(&format!("run {space} --follow"))
    }

    fn asked(&self, space: &str, what: &str, text: &str) -> Value {
        let encoded: String = text.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let bearer = format!("Bearer {}", self.hub.token("admin"));
        let path = format!("/?{what}={encoded}");
        let mut stream = TcpStream::connect(("127.0.0.1", self.hub.port)).expect("the Hub listens");
        // Longer than the application's own limit and the Hub's, so that it
        // is one of them that says what took too long.
        stream.set_read_timeout(Some(ANSWER)).unwrap();
        let reply = common::exchange(
            &mut stream,
            "GET",
            &self.hub.space_host(space),
            &path,
            &[("Authorization", &bearer)],
            None,
        );
        assert_eq!(reply.status, 200, "{space}, {text}: {}", reply.text());
        reply.json()
    }

    /// What `command` prints in the application of `space`, errors too.
    fn ask(&self, space: &str, command: &str) -> String {
        let answer = self.asked(space, "sh", command);
        answer["said"].as_str().unwrap().to_owned()
    }

    fn instance(&self, space: &str) -> String {
        let answer = self.asked(space, "sh", "true");
        answer["instance"].as_str().unwrap().to_owned()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        common::delete_spaces(&mut self.hub);
    }
}

/// CUJ-GX1: `ingest` writes, `board` reads. What the owner of a file keeps
/// from its group is kept from the other space, and counted. A redeploy and
/// a rollback keep the mount.
#[test]
fn one_space_writes_and_another_reads() {
    let world = World::new();
    world.galaxy("analytics");
    const WRITER: &str = r#"set -eu
cd "$OPENSEAT_VOLUME_SHARED"
echo "place $PWD user $(id -u)"
echo rows > rows; chmod 0640 rows
echo secret > private; chmod 0600 private
mkdir sub; echo below > sub/file
mkdir modes; echo "kept: $(chmod 750 modes 2>&1 | sed 's/.*: //') $(stat -c %a modes)"
chmod 00750 modes && echo "taken: done"
python3 - <<'PY'
import sqlite3
with sqlite3.connect("facts.db") as db:
    db.execute("CREATE TABLE facts (name TEXT)")
    db.execute("INSERT INTO facts VALUES ('written by ingest')")
PY
"#;
    world.job("ingest", Some("analytics"), WRITER);
    let board = world.application("board", Some("analytics"));
    let before = world.instance("board");
    world.done("galaxy volume mount analytics shared ingest");
    let written = world.run_job("ingest");
    world.refused(
        "galaxy volume mount analytics shared board",
        "volume.writer_taken",
    );
    world.done("galaxy volume mount analytics shared board --read-only");
    assert_ne!(world.instance("board"), before, "the instance was replaced");

    let reads = |when: &str| {
        let said = world.ask(
            "board",
            "cd \"$OPENSEAT_VOLUME_SHARED\" && cat rows sub/file",
        );
        assert_eq!(said, "rows\nbelow\n", "{when}");
    };
    reads("mounted");
    const FACTS: &str = r#"
import os, sqlite3
db = sqlite3.connect(f"file:{os.environ['OPENSEAT_VOLUME_SHARED']}/facts.db?mode=ro", uri=True)
print(db.execute("SELECT name FROM facts").fetchall())
"#;
    let facts = world.asked("board", "py", FACTS);
    assert_eq!(facts["said"], "[('written by ingest',)]\n");

    let modes = world.ask(
        "board",
        "cd \"$OPENSEAT_VOLUME_SHARED\" && stat -c '%n %a' rows private sub/file",
    );
    assert!(modes.contains("rows 640\nprivate 600\n"), "{modes}");
    if confined() {
        let user = world.ask("board", "id -u");
        assert!(written.contains("place /mnt/shared user "), "{written}");
        assert!(
            !written.contains(&format!("user {user}")),
            "each space is a user of its own: {written} {user}"
        );
        // One group, given by the directories, and the volume's file mode
        // mask for what the job did not set itself.
        assert!(modes.contains("sub/file 660\n"), "{modes}");
        let groups = world.ask(
            "board",
            "id -G; stat -c %g /mnt/shared /mnt/shared/sub/file",
        );
        let lines: Vec<&str> = groups.lines().collect();
        assert_eq!(lines[1], lines[2], "{groups}");
        assert!(
            lines[0].split(' ').any(|group| group == lines[1]),
            "{groups}"
        );
        // On `systemd` the bit that gives the group cannot be set by a
        // program, so a `chmod` that would keep it on a directory is refused;
        // one that takes it away is not (docs/galaxies.md, "Files and their
        // modes"). On `podman` the bit is kept.
        let kept = match test_backend() {
            TestBackend::Podman => "kept:  2750\n",
            _ => "kept: Operation not permitted 2770\n",
        };
        assert!(written.contains(kept), "{written}");
        assert!(written.contains("taken: done"), "{written}");
        let private = world.ask("board", "cat /mnt/shared/private");
        assert!(private.contains("Permission denied"), "{private}");
        for write in [
            "echo x > new",
            "echo x >> sub/file",
            "rm -f rows",
            "mkdir other",
        ] {
            let said = world.ask("board", &format!("cd /mnt/shared && {write}"));
            assert!(said.contains("Read-only file system"), "{write}: {said}");
        }
        let write = "try:\n open('/mnt/shared/new', 'w')\nexcept OSError as e:\n print(e.errno)";
        assert_eq!(world.asked("board", "py", write)["said"], "30\n", "EROFS");
    }
    let shown = world.data("galaxy volume show analytics shared --measure");
    // Only a kind that gives volumes a group can say what is outside it.
    let unshared = u64::from(confined());
    assert_eq!(shown["unshared_files"], unshared, "{shown}");

    std::fs::write(board.join("main.py"), format!("{PROBE}\n# again\n")).unwrap();
    world.deploy(&board, None);
    reads("deployed again");
    world.done("rollback 1 --space board");
    reads("rolled back");
}

/// Two spaces, so two users where the kind has them, change one file by its group once
/// the owner of the volume says that several write.
#[test]
fn two_spaces_change_one_file() {
    let world = World::new();
    world.galaxy("analytics");
    for space in ["left", "right"] {
        world.application(space, Some("analytics"));
    }
    world.done("galaxy volume mount analytics shared left");
    world.refused(
        "galaxy volume mount analytics shared right",
        "volume.writer_taken",
    );
    world.done("galaxy volume resize analytics shared --shared-writers on");
    world.done("galaxy volume mount analytics shared right");
    let add = |space: &str| {
        let command = format!("cd \"$OPENSEAT_VOLUME_SHARED\" && echo {space} >> both && cat both");
        world.ask(space, &command)
    };
    assert_eq!(add("left"), "left\n");
    assert_eq!(add("right"), "left\nright\n");
    assert_eq!(add("left"), "left\nright\nleft\n");
    if confined() {
        assert_ne!(world.ask("left", "id -u"), world.ask("right", "id -u"));
    }
}

/// A run keeps the mount it began with. While it goes, no other space
/// becomes the writer.
#[test]
fn a_run_keeps_its_mount_while_the_mounts_change() {
    let world = World::new();
    world.galaxy("analytics");
    const SLOW: &str = r#"set -eu
cd "${OPENSEAT_VOLUME_SHARED:?no volume}"
touch begun
for _ in $(seq 600); do [ -e go ] && break; sleep 0.2; done
[ -e go ]
echo "last words" > late; chmod 0640 late
echo finished
"#;
    world.job("ingest", Some("analytics"), SLOW);
    for space in ["reader", "next"] {
        world.application(space, Some("analytics"));
    }
    world.done("galaxy volume mount analytics shared ingest");
    world.done("galaxy volume mount analytics shared reader --read-only");
    let token = world.hub.token("admin");
    let api = |method: &str, path: &str| world.hub.api(method, path, Some(&token), None);
    let asked = api("POST", "/api/v1/spaces/ingest/runs");
    assert_eq!(asked.status, 202, "{}", asked.text());
    let run = asked.json()["id"].as_str().unwrap().to_owned();
    const LOOK: &str = "ls \"$OPENSEAT_VOLUME_SHARED\"";
    let limit = Duration::from_secs(120);
    world.hub.wait_for("the run to begin", limit, || {
        world.ask("reader", LOOK).contains("begun").then_some(())
    });

    world.done("galaxy volume unmount analytics shared ingest");
    world.refused(
        "galaxy volume mount analytics shared next",
        "volume.writer_taken",
    );
    let state = || {
        let reply = api("GET", &format!("/api/v1/runs/{run}"));
        reply.json()["state"].as_str().unwrap().to_owned()
    };
    assert_eq!(state(), "running");
    // The owner of the volume lets several write; then `next` may, beside
    // the run, and gives it the word to go on.
    world.done("galaxy volume resize analytics shared --shared-writers on");
    world.done("galaxy volume mount analytics shared next");
    world.ask("next", "touch \"$OPENSEAT_VOLUME_SHARED/go\"");
    world.hub.wait_for("the run to end", limit, || {
        (!matches!(state().as_str(), "queued" | "running")).then_some(())
    });
    assert_eq!(
        state(),
        "succeeded",
        "{}",
        world.done(&format!("runs log {run}"))
    );
    let late = world.ask("reader", "cat \"$OPENSEAT_VOLUME_SHARED/late\"");
    assert_eq!(late, "last words\n");
    // The next run has no volume.
    let ran = world.run("run ingest --follow");
    assert_ne!(ran.code, 0, "{}", ran.all());
    assert!(ran.all().contains("no volume"), "{}", ran.all());
}

/// G-4: who does not mount a volume does not reach it: a space of the same
/// galaxy, one that had it mounted before, one of another galaxy with a
/// volume of its own, and a person's own space.
#[test]
fn another_space_cannot_reach_the_volume() {
    let world = World::new();
    world.galaxy("analytics");
    world.galaxy("finance");
    world.application("holder", Some("analytics"));
    world.application("plain", Some("analytics"));
    world.application("former", Some("analytics"));
    world.application("sales", Some("finance"));
    world.application("own", None);
    world.done("galaxy volume mount analytics shared holder");
    world.done("galaxy volume mount analytics shared former --read-only");
    world.done("galaxy volume mount finance shared sales");
    let found = world.ask(
        "holder",
        "cd \"$OPENSEAT_VOLUME_SHARED\" && echo of-analytics > marker-of-analytics && \
         chmod 0644 marker-of-analytics && stat -c %g . && pwd",
    );
    let mut found = found.lines();
    let (group, _) = (found.next().unwrap(), found.next().unwrap());
    let read = "cat \"$OPENSEAT_VOLUME_SHARED/marker-of-analytics\"";
    assert_eq!(world.ask("former", read), "of-analytics\n");
    world.done("galaxy volume unmount analytics shared former");

    for space in ["plain", "former", "own"] {
        let said = world.ask(space, "env | grep ^OPENSEAT_VOLUME; ls -A /mnt 2>&1");
        assert!(!said.contains("OPENSEAT_VOLUME"), "{space}: {said}");
        assert!(!said.contains("shared"), "{space}: {said}");
    }
    let listed = world.ask("sales", "ls -A \"$OPENSEAT_VOLUME_SHARED\"");
    assert_eq!(listed, "", "the volume of finance is another one");
    if !confined() {
        // `process` keeps nothing apart (DL-23): the variable is all it has.
        return;
    }
    let id = world.data("galaxy volume show analytics shared")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let there = kept_in().join(id);
    const FIND: &str = "find / -path /proc -prune -o -name marker-of-analytics -print 2>/dev/null";
    let seen = world.ask("holder", FIND);
    assert_eq!(seen, "/mnt/shared/marker-of-analytics\n", "it can be found");
    for space in ["plain", "former", "sales", "own"] {
        let groups = world.ask(space, "id -G");
        assert!(
            !groups.split_whitespace().any(|have| have == group),
            "{space} has the group {group}: {groups}"
        );
        // By the host's path, by the view of any process it can see, and by
        // any name.
        let tried = world.ask(
            space,
            &format!(
                "cat '{0}/marker-of-analytics'; ls '{0}'; \
                 cat /proc/[0-9]*/root/mnt/shared/marker-of-analytics; \
                 cat /proc/[0-9]*/cwd/marker-of-analytics; \
                 {FIND}; echo tried",
                there.display()
            ),
        );
        assert!(
            tried.lines().any(|line| line == "tried"),
            "{space}: {tried}"
        );
        assert!(
            !tried.lines().any(|line| line == "of-analytics"),
            "{space}: {tried}"
        );
        assert!(
            !tried
                .lines()
                .any(|line| line.starts_with('/') && line.ends_with("/marker-of-analytics")),
            "{space}: {tried}"
        );
    }
}

/// One job writes, another reads, and a third, which mounts nothing, finds
/// nothing. Jobs of bash only, so nothing is fetched from a package index.
#[test]
fn one_job_writes_and_another_reads() {
    let world = World::new();
    world.galaxy("analytics");
    // The file has a name that no program of the machine has: it is looked
    // for by its name below.
    const WRITE: &str = "set -eu\ncd \"$OPENSEAT_VOLUME_SHARED\"\necho rows > rows-of-ingest\n\
                         echo \"writer $(id -u) $(stat -c %a rows-of-ingest)\"\necho \"of $(stat -c %g .)\"\n";
    const READ: &str = "set -eu\ncat \"$OPENSEAT_VOLUME_SHARED/rows-of-ingest\"\necho \"reader $(id -u)\"\n\
                        touch \"$OPENSEAT_VOLUME_SHARED/new\" || echo refused\n";
    world.job("ingest", Some("analytics"), WRITE);
    world.job("board", Some("analytics"), READ);
    world.done("galaxy volume mount analytics shared ingest");
    world.done("galaxy volume mount analytics shared board --read-only");
    let wrote = world.run_job("ingest");
    let read = world.run_job("board");
    assert!(read.contains("rows\n"), "{read}");
    if !confined() {
        return;
    }
    assert!(read.contains("Read-only file system"), "{read}");
    assert!(read.contains("refused\n"), "{read}");
    // A file that a program makes is for the volume's group.
    assert!(wrote.contains(" 660\n"), "{wrote}");
    let user = |said: &str, who: &str| {
        let line = said.lines().find_map(|l| l.split_once(who));
        let id = line.and_then(|(_, rest)| rest.split_whitespace().next());
        id.unwrap_or_else(|| panic!("no `{who}`: {said}"))
            .to_owned()
    };
    assert_ne!(user(&wrote, "writer "), user(&read, "reader "));
    let id = world.data("galaxy volume show analytics shared")["id"].clone();
    let there = kept_in().join(id.as_str().unwrap());
    let plain = format!(
        "env | grep ^OPENSEAT_VOLUME; ls -A /mnt 2>&1; echo \"groups $(id -G)\"\n\
         cat '{0}/rows-of-ingest' 2>&1; ls '{0}' 2>&1\n\
         cat /proc/[0-9]*/root/mnt/shared/rows-of-ingest 2>/dev/null\n\
         find / -path /proc -prune -o -name rows-of-ingest -print 2>/dev/null; echo tried\n",
        there.display()
    );
    world.job("plain", Some("analytics"), &plain);
    let found = world.run_job("plain");
    assert!(found.contains("tried\n"), "{found}");
    for of_the_volume in [
        "OPENSEAT_VOLUME",
        "/rows-of-ingest\n",
        "\nrows-of-ingest\n",
        "\nrows\n",
        "shared\n",
    ] {
        // The path that was tried is in the refusals only.
        let seen = found.lines().filter(|line| !line.contains("No such file"));
        let seen: String = seen.map(|line| format!("\n{line}\n")).collect();
        assert!(!seen.contains(of_the_volume), "{of_the_volume}: {found}");
    }
    let groups = found.lines().find_map(|l| l.split_once("groups "));
    let (_, groups) = groups.unwrap_or_else(|| panic!("no groups: {found}"));
    let group = user(&wrote, "of ");
    assert!(!groups.split(' ').any(|have| have == group), "{found}");
}

/// The same for a job alone, which needs nothing from a package index.
#[test]
fn a_job_cannot_change_the_project_of_its_files() {
    let world = World::new();
    world.galaxy("analytics");
    let script = format!("python3 - <<'PY'\n{PROJECT}\nPY\n");
    world.job("ingest", Some("analytics"), &script);
    world.done("galaxy volume mount analytics shared ingest");
    let said = world.run_job("ingest");
    for call in ["fssetxattr", "setflags", "file_setattr"] {
        // That the calls were made is seen; nothing is refused on `process`.
        assert_eq!(said.matches(&format!("{call} ")).count(), 2, "{said}");
        // On `podman` the kernel refuses to take the project's flag from a
        // file that has it. These have none: their volume has no hard quota.
        if call == "setflags" && test_backend() == TestBackend::Podman {
            continue;
        }
        let done = said.matches(&format!("{call} done")).count();
        assert!(!confined() || done == 0, "{call}: {said}");
    }
}

/// GX-29: no program of a space changes the project of its files, which is
/// what a hard quota counts by: not the application, not its child, and not
/// a run. On `systemd` the filter answers, on `podman` the kernel, whether
/// the file system has projects or not.
#[test]
fn a_program_cannot_change_the_project_of_its_files() {
    let world = World::new();
    world.galaxy("analytics");
    world.application("board", Some("analytics"));
    let script = format!(
        "python3 - <<'PY'\n{PROJECT}\nPY\nmkdir -p \"$OPENSEAT_VOLUME_SHARED/run\"\n\
         chattr -p 12345 \"$OPENSEAT_VOLUME_SHARED/run\" 2>&1; chattr +P \"$OPENSEAT_VOLUME_SHARED/run\" 2>&1; \
         chattr -P \"$OPENSEAT_VOLUME_SHARED/run\" 2>&1; true\n"
    );
    world.job("ingest", Some("analytics"), &script);
    world.done("galaxy volume resize analytics shared --shared-writers on");
    for space in ["board", "ingest"] {
        world.done(&format!("galaxy volume mount analytics shared {space}"));
    }
    let application = world.asked("board", "py", PROJECT)["said"].clone();
    let child = world.ask(
        "board",
        &format!(
            "\"$(command -v python3)\" - <<'PY'\n{PROJECT}\nPY\n\
             mkdir -p \"$OPENSEAT_VOLUME_SHARED/child\"; \
             chattr -p 12345 \"$OPENSEAT_VOLUME_SHARED/child\"; \
             chattr +P \"$OPENSEAT_VOLUME_SHARED/child\"; \
             chattr -P \"$OPENSEAT_VOLUME_SHARED/child\"; true"
        ),
    );
    let run = world.run_job("ingest");
    if !confined() {
        // Nothing is refused on `process`; that the calls were made is seen.
        for said in [application.as_str().unwrap(), &child, &run] {
            assert_eq!(said.matches("fssetxattr ").count(), 2, "{said}");
        }
        return;
    }
    if test_backend() == TestBackend::Podman {
        // The kernel lets nobody in another user namespace than the host's
        // change a project, and the filter does not know `file_setattr`.
        for said in [application.as_str().unwrap(), &child, &run] {
            assert_eq!(said.matches("fssetxattr 22\n").count(), 2, "EINVAL: {said}");
            assert_eq!(said.matches("file_setattr ").count(), 2, "{said}");
            assert!(!said.contains("file_setattr done"), "{said}");
        }
        return;
    }
    for (who, said) in [
        ("the application", application.as_str().unwrap()),
        ("a child", &child),
        ("a run", &run),
    ] {
        for call in ["fssetxattr", "setflags", "file_setattr"] {
            let refused = said.matches(&format!("{call} 1\n")).count();
            assert_eq!(refused, 2, "{who}, {call}, EPERM: {said}");
        }
        if who != "the application" {
            let refused = said.matches("Operation not permitted").count();
            assert_eq!(refused, 3, "{who}, chattr: {said}");
        }
    }
}
