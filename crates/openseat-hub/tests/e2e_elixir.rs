//! Elixir content for real: a Hub on the testing-only `process` backend, the
//! `openseat` CLI, and a real Erlang, Elixir and Mix.
//!
//! The toolchain is the one `OPENSEAT_TEST_ELIXIR`, `OPENSEAT_TEST_ERLANG`
//! and `OPENSEAT_TEST_MIX_HOME` name (`openseat-exec`'s
//! `tests/support/elixir.rs`). The fixture is `tests/fixtures/elixir-plug`,
//! whose packages come from a stand-in repository on this machine, so
//! nothing needs the internet.
//!
//! The Hub runs inside the test, behind its real listener, and not as the
//! program `openseat-hub`: that program runs `openseat-mix` from the place
//! where the packages of a release put it, and its build proxy lets a build
//! reach port 443 alone, where no test can listen. Those two settings, and
//! the stand-in's certificate, are given to the `process` backend here; all
//! else is made from the configuration.
//!
//! Builds are slow, so one test goes the whole way of one application, and
//! another that of its migration.

mod common;
#[path = "../../openseat-exec/tests/support/elixir.rs"]
mod elixir;
#[path = "../../openseat-exec/tests/support/elixir_project.rs"]
mod elixir_project;
#[path = "common/plain_hub.rs"]
mod plain_hub;
#[path = "../../openseat-mix/tests/stand_in/mod.rs"]
mod stand_in;

use common::{CONTENT_DOMAIN, Ran};
use elixir::{TestElixir, elixir_toolchain};
use elixir_project::{lockfile, packages};
use openseat_exec::process::ProcessBackend;
use openseat_types::api::instances::{Instance, InstanceState};
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::Layout;
use plain_hub::PlainHub;
use stand_in::{Package, Repository};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SPACE: &str = "plug-fixture";
/// Longer than any stop here takes, on a busy machine too: what ends sooner
/// was not killed.
const STOP_GRACE: Duration = Duration::from_secs(40);
/// What the fixture writes when it was stopped, and not when it was killed.
const IN_ORDER: &str = "hello: stopped in order";

/// `openseat-mix` beside the test programs, where a build of the workspace
/// puts it, else built once more.
fn mix_program() -> PathBuf {
    let hub = common::hub_binary();
    let program = hub.with_file_name("openseat-mix");
    if !program.is_file() {
        let mut build = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        build.current_dir(env!("CARGO_MANIFEST_DIR")).args([
            "build",
            "--locked",
            "-p",
            "openseat-mix",
        ]);
        if hub.parent().is_some_and(|dir| dir.ends_with("release")) {
            build.arg("--release");
        }
        let built = build.status().is_ok_and(|status| status.success());
        assert!(
            built && program.is_file(),
            "run `cargo build -p openseat-mix` first: {} is not there",
            program.display()
        );
    }
    program
}

fn version(found: &TestElixir) -> String {
    let path = format!("{}/bin:/usr/bin:/bin", found.erlang.display());
    let output = Command::new(&found.elixir)
        .arg("--short-version")
        .env_clear()
        .env("PATH", path)
        .env("LANG", "C.UTF-8")
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// The Hub of the test, and the repository its builds take packages from.
struct World {
    hub: PlainHub,
    layout: Layout,
    packages: Vec<(&'static str, Package)>,
    _repository: Repository,
}

impl Drop for World {
    /// Instances outlive a Hub, and environments are read-only: the first
    /// are ended and the second opened, so that the directory goes.
    fn drop(&mut self) {
        let dir = self.hub.dir.path().display().to_string();
        let _ = Command::new("pkill")
            .args(["-9", "-f", &format!("{dir}/")])
            .status();
        let _ = Command::new("chmod").args(["-R", "u+w", &dir]).status();
    }
}

impl World {
    fn start(found: &TestElixir) -> World {
        let packages = packages();
        let archives: Vec<Package> = packages.iter().map(|(_, p)| p.clone()).collect();
        let repository = Repository::start(&archives);
        let extra = format!(
            "[repositories]\nallowed_hosts = [\"localhost\"]\nhex = \"{}\"\n\n\
             [[interpreters.elixir]]\nversion = \"{}\"\npath = \"{}\"\nerlang = \"{}\"\n\
             mix_home = \"{}\"\n",
            repository.url(),
            version(found),
            found.elixir.display(),
            found.erlang.display(),
            found.mix_home.display(),
        );
        let content = format!("mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n");
        let hub = PlainHub::start_on(&content, &extra, &|config| {
            let mut builds = openseat_hub::config::build_settings(config);
            builds.mix_program = mix_program();
            builds.proxy_ports = vec![repository.port()];
            builds.extra_env = [(
                "SSL_CERT_FILE".to_owned(),
                repository.ca_file().to_string_lossy().into_owned(),
            )]
            .into();
            Arc::new(ProcessBackend::new(
                openseat_hub::config::layout(config),
                builds,
            ))
        });
        hub.recover();
        World {
            layout: openseat_hub::config::layout(&hub.app.config),
            hub,
            packages,
            _repository: repository,
        }
    }

    /// The fixture as a project of the space.
    fn project(&self) -> PathBuf {
        let dir = self.hub.dir.path().join("project");
        elixir_project::copy(&elixir_project::fixture("elixir-plug"), &dir);
        // A Git dependency is fetched from port 443 only, so its place is
        // in the tests of `openseat-exec` and `openseat-mix`.
        let from = text(&dir.join("mix.exs"));
        let icons = from.find("      # As Phoenix takes its icons.").unwrap();
        let end = icons + from[icons..].find("depth: 1}").unwrap() + "depth: 1}".len();
        let mix = format!("{}{}", &from[..icons], &from[end..]);
        // A release that starts again once it read its settings writes them
        // to `RELEASE_TMP`, secrets included.
        let mix = replaced(
            &mix,
            "deps: deps()]",
            "deps: deps(),\n     releases: [hello: [reboot_system_after_config: true]]]",
        );
        std::fs::write(dir.join("mix.exs"), mix).unwrap();
        let hello = dir.join("lib/hello.ex");
        let mut code = text(&hello);
        for line in [
            "  @icon File.read!(\"deps/icons/optimized/a.svg\")\n",
            "  def answer(\"/icon\"), do: {\"200 OK\", @icon}\n",
        ] {
            code = replaced(&code, line, "");
        }
        std::fs::write(hello, code).unwrap();
        let runtime = dir.join("config/runtime.exs");
        let more = "\nconfig :hello, api_key: System.get_env(\"API_KEY\")\n";
        std::fs::write(&runtime, text(&runtime) + more).unwrap();
        let lock = lockfile(&self.packages, &["greeting", "tiny_erl", "tiny_http"], "");
        std::fs::write(dir.join("mix.lock"), lock).unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!(
                "schema_version = 1\n\n[space]\nname = \"{SPACE}\"\ntype = \"elixir\"\n\n\
                 [capacity]\nstop_grace = \"{}s\"\ndrain_timeout = \"1s\"\n",
                STOP_GRACE.as_secs()
            ),
        )
        .unwrap();
        dir
    }

    /// The CLI, as the administrator.
    fn cli(&self, cwd: &Path, args: &[&str], stdin: Option<&str>) -> Ran {
        let mut command = common::cli_command(&self.hub.dir.path().join("cli"), args);
        command
            .current_dir(cwd)
            .env("OPENSEAT_SERVER", self.hub.origin())
            .env("OPENSEAT_TOKEN", &self.hub.admin);
        common::run(command, stdin).ok()
    }

    fn host(&self) -> String {
        format!("{SPACE}.{CONTENT_DOMAIN}")
    }

    /// The id the Hub gave the space.
    fn space(&self) -> SpaceId {
        let path = format!("/api/v1/spaces/{SPACE}");
        let answer = self.hub.api("GET", &path, Some(&self.hub.admin), None);
        assert_eq!(answer.status, 200, "{}", answer.text());
        serde_json::from_value(answer.json()["id"].take()).unwrap()
    }

    /// `openseat deploy` of a version that does not become active.
    fn refused(&self, project: &Path) -> String {
        let mut command = common::cli_command(&self.hub.dir.path().join("cli"), &["deploy"]);
        command
            .current_dir(project)
            .env("OPENSEAT_SERVER", self.hub.origin())
            .env("OPENSEAT_TOKEN", &self.hub.admin);
        let ran = common::run(command, None);
        assert_ne!(ran.code, 0, "{}", ran.all());
        ran.all()
    }

    /// Nothing is left of a migration that had this `RELEASE_TMP`: no
    /// process, whatever its group, and no directory of any run.
    fn nothing_is_left_of(&self, release_tmp: &str) {
        within(Duration::from_secs(20), "the end of the migration", || {
            let left = processes_with("RELEASE_TMP", release_tmp);
            left.is_empty().then_some(())
        });
        let runs = self.layout.run_run_dir(&InstanceId::new());
        let runs = runs.parent().unwrap();
        assert!(Path::new(release_tmp).starts_with(runs), "{release_tmp}");
        within(Duration::from_secs(20), "the directory of the run", || {
            let left = std::fs::read_dir(runs).map_or(0, Iterator::count);
            (left == 0).then_some(())
        });
    }

    /// What the application answers through the Hub's proxy.
    fn get(&self, path: &str) -> String {
        let bearer = format!("Bearer {}", self.hub.admin);
        let host = format!("{}:{}", self.host(), self.hub.port);
        let headers = [("Authorization", bearer.as_str())];
        let reply = common::http(self.hub.port, "GET", &host, path, &headers, None);
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
        reply.text()
    }

    /// The one instance that serves, once it is there.
    fn serving(&self) -> Instance {
        let path = format!("/api/v1/spaces/{SPACE}/instances");
        within(Duration::from_secs(60), "one instance that serves", || {
            let answer = self.hub.api("GET", &path, Some(&self.hub.admin), None);
            assert_eq!(answer.status, 200, "{}", answer.text());
            let items = answer.json()["items"].take();
            let instances: Vec<Instance> = serde_json::from_value(items).unwrap();
            let mut ready = instances
                .into_iter()
                .filter(|i| i.state == InstanceState::Ready && i.spec_current);
            ready.next().filter(|_| ready.next().is_none())
        })
    }

    fn run_dir(&self, instance: &Instance) -> PathBuf {
        self.layout.instance_run_dir(&instance.id)
    }

    /// Waits for the end of an instance that the Hub was asked to replace or
    /// remove at `asked`. It ended by itself and in order, and left nothing.
    fn ended_in_order(&self, instance: &Instance, asked: Instant) {
        let id = instance.id.as_str();
        within(STOP_GRACE + Duration::from_secs(20), "the stop", || {
            processes(id).is_empty().then_some(())
        });
        // The Hub kills after the grace, which began after `asked`.
        let took = asked.elapsed();
        assert!(
            took < STOP_GRACE,
            "{id} ended after {took:?}: it was killed"
        );
        let log = text(&self.layout.instance_logs().join(format!("{id}.log")));
        for line in ["SIGTERM received - shutting down", IN_ORDER] {
            assert_eq!(log.matches(line).count(), 1, "`{line}` in\n{log}");
        }
        within(Duration::from_secs(10), "the runtime directory", || {
            (!self.run_dir(instance).exists()).then_some(())
        });
    }
}

fn within<T>(limit: Duration, what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let since = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(since.elapsed() < limit, "{what}: not within {limit:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `text` with the one place of `from` replaced.
fn replaced(text: &str, from: &str, to: &str) -> String {
    assert_eq!(text.matches(from).count(), 1, "`{from}` in\n{text}");
    text.replace(from, to)
}

fn mode(path: &Path) -> u32 {
    let meta = std::fs::symlink_metadata(path).unwrap();
    assert!(meta.is_dir(), "{} is no directory", path.display());
    meta.permissions().mode() & 0o7777
}

/// The variables of a process, none when it is gone or another user's.
fn variables(pid: u32) -> BTreeMap<String, String> {
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .split('\0')
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// Every process that was started with the variables of this instance,
/// whatever its group or session: Erlang gives its helpers their own.
fn processes(instance: &str) -> Vec<u32> {
    processes_with("OPENSEAT_INSTANCE", instance)
}

/// Every process that was started with this value of the variable.
fn processes_with(name: &str, value: &str) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|pid| variables(*pid).get(name).is_some_and(|is| is == value))
        .collect()
}

/// The inodes of the sockets these processes hold.
fn sockets(pids: &[u32]) -> HashSet<String> {
    pids.iter()
        .flat_map(|pid| std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap())
        .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .filter_map(|to| {
            let inode = to.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
            Some(inode.to_owned())
        })
        .collect()
}

/// The lines of a table of `/proc/net` whose column `inode` is one of these.
fn lines_of(table: &str, column: usize, inodes: &HashSet<String>) -> Vec<String> {
    std::fs::read_to_string(format!("/proc/net/{table}"))
        .unwrap_or_default()
        .lines()
        .filter(|line| {
            let inode = line.split_whitespace().nth(column);
            inode.is_some_and(|inode| inodes.contains(inode))
        })
        .map(str::to_owned)
        .collect()
}

/// Every entry below `dir`, itself included, with its data.
fn entries(dir: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let mut found = Vec::new();
    let mut left = vec![dir.to_owned()];
    while let Some(path) = left.pop() {
        // What goes meanwhile is not there.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            let inside = std::fs::read_dir(&path).into_iter().flatten().flatten();
            left.extend(inside.map(|entry| entry.path()));
        }
        found.push((path, meta));
    }
    found
}

/// Kind and mode, size, times and content of an entry. The time of its last
/// change, the second of the two, cannot be set back.
type Entry = (u32, u64, i128, i128, String);

/// What a tree is, entry by entry.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Entry> {
    entries(dir)
        .into_iter()
        .map(|(path, meta)| {
            let content = if meta.is_file() {
                stand_in::sha256(&std::fs::read(&path).unwrap())
            } else {
                String::new()
            };
            let at = |s: i64, ns: i64| i128::from(s) * 1_000_000_000 + i128::from(ns);
            let modified = at(meta.mtime(), meta.mtime_nsec());
            let changed = at(meta.ctime(), meta.ctime_nsec());
            let value = (meta.mode(), meta.len(), modified, changed, content);
            (path, value)
        })
        .collect()
}

/// The files below `dir` that hold `secret`: as it is, or as a release
/// writes a text into its settings, a number for each byte.
fn files_with(dir: &Path, secret: &str) -> Vec<PathBuf> {
    let numbers: Vec<String> = secret.bytes().map(|byte| byte.to_string()).collect();
    let forms = [secret.to_owned(), numbers.join(",")];
    let holds = |path: &Path| {
        std::fs::read(path).is_ok_and(|bytes| {
            forms.iter().any(|form| {
                let form = form.as_bytes();
                bytes.windows(form.len()).any(|part| part == form)
            })
        })
    };
    entries(dir)
        .into_iter()
        .filter(|(path, meta)| meta.is_file() && holds(path))
        .map(|(path, _)| path)
        .collect()
}

/// The names at the top of the shared `/tmp`.
fn shared_tmp() -> BTreeSet<PathBuf> {
    std::fs::read_dir("/tmp")
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .collect()
}

/// What a release would leave in the shared `/tmp`. Other tests write there
/// at the same time, so what is new is looked at: a name of the release or
/// of Erlang, or a file with the secret.
fn left_in_shared_tmp(before: &BTreeSet<PathBuf>, secret: &str) -> Vec<PathBuf> {
    shared_tmp()
        .difference(before)
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            ["hello", "openseat-release", "erl", "release"]
                .iter()
                .any(|own| name.starts_with(own))
                || (path.is_file() && !files_with(path, secret).is_empty())
        })
        .cloned()
        .collect()
}

#[test]
fn a_plug_application_is_deployed_and_served() {
    let Some(found) = elixir_toolchain("a_plug_application_is_deployed_and_served") else {
        return;
    };
    let shared = shared_tmp();
    let world = World::start(&found);
    let project = world.project();

    // The first deployment builds, and the application answers.
    let first = world.cli(&project, &["deploy"], None);
    for expected in [
        "compile  this backend does not close the network",
        "release  ",
        &format!(" with {} ", found.elixir.display()),
        " (Erlang/OTP ",
    ] {
        assert!(first.all().contains(expected), "{}", first.all());
    }
    assert_eq!(world.get("/"), "hello");
    let one = world.serving();
    let pids = processes(one.id.as_str());
    assert!(!pids.is_empty());
    let run_dir = world.run_dir(&one);
    let release_tmp = run_dir.join("release");

    listens_on_its_socket_alone(&pids, &run_dir);
    its_variables_reach_it(&world, &pids, &run_dir);

    // The settings of the first start are in the instance's own directory.
    assert_eq!(mode(&release_tmp), 0o700);
    assert_eq!(settings_in(&release_tmp).len(), 1);

    // Nothing in the environment is newer than the start of the instance.
    let environment = environment(&pids);
    let built = tree(&environment);
    assert!(built.contains_key(&environment.join("bin/openseat-release")));
    let started = i128::from(one.started_at.as_millis()) * 1_000_000;
    for (path, (_, _, _, changed, _)) in &built {
        assert!(*changed <= started, "written to: {}", path.display());
    }

    // With a secret there is a new instance, and the old one is stopped.
    let secret = format!("not-a-real-key-{}", one.id);
    let set = ["secrets", "set", "API_KEY", "--space", SPACE];
    let asked = Instant::now();
    world.cli(&project, &set, Some(&secret));
    world.ended_in_order(&one, asked);
    let two = world.serving();
    assert_ne!(two.id, one.id);
    assert_eq!(world.get("/env/API_KEY"), "set");
    // The release wrote the secret into its settings, and they are in its
    // own directory and nowhere else.
    let release_tmp = world.run_dir(&two).join("release");
    assert_eq!(mode(&release_tmp), 0o700);
    let settings = settings_in(&release_tmp);
    assert_eq!(files_with(world.hub.dir.path(), &secret), settings);
    assert_eq!(settings.len(), 1);
    assert_eq!(left_in_shared_tmp(&shared, &secret), Vec::<PathBuf>::new());

    // A second deployment without a change builds nothing.
    let asked = Instant::now();
    let second = world.cli(&project, &["deploy"], None);
    let reused = "the environment exists already; nothing is built";
    assert!(second.all().contains(reused), "{}", second.all());
    assert!(!second.all().contains("compile  "), "{}", second.all());
    assert_eq!(world.get("/"), "hello");
    world.ended_in_order(&two, asked);
    let three = world.serving();
    assert_eq!(three.version, 2);
    assert_eq!(
        self::environment(&processes(three.id.as_str())),
        environment
    );

    // Three instances ran from the environment, and it is what it was.
    assert_eq!(tree(&environment), built);

    // A changed source is built again.
    let hello = project.join("lib/hello.ex");
    let code = replaced(&text(&hello), "Greeting.hello()}", "\"hello again\"}");
    std::fs::write(&hello, code).unwrap();
    let third = world.cli(&project, &["deploy"], None);
    assert!(
        third
            .all()
            .contains("compile  this backend does not close the network"),
        "{}",
        third.all()
    );
    assert_eq!(world.get("/"), "hello again");
    let four = world.serving();
    assert_ne!(self::environment(&processes(four.id.as_str())), environment);

    // After the space is deleted nothing of it runs, and no file has the
    // secret.
    let asked = Instant::now();
    let delete = ["delete", "--space", SPACE, "--yes"];
    world.cli(&project, &delete, None);
    world.ended_in_order(&four, asked);
    assert_eq!(
        files_with(world.hub.dir.path(), &secret),
        Vec::<PathBuf>::new()
    );
    assert_eq!(left_in_shared_tmp(&shared, &secret), Vec::<PathBuf>::new());
}

/// The start of a migration: the variables it has, for the test, and a line
/// in the file that says who ran.
const NOTES: &str = r##"
    data = System.fetch_env!("OPENSEAT_DATA_DIR")
    names = for {name, value} <- System.get_env(), do: "#{name}=#{value}\0"
    File.write!(Path.join(data, "variables.new"), names)
    File.rename!(Path.join(data, "variables.new"), Path.join(data, "variables"))
    File.write!(Path.join(data, "order"), "migrate\n", [:append])
    table = Path.join(data, "table")
"##;

/// Gives the project this migration.
fn migrates(project: &Path, body: &str) {
    let code = format!("defmodule Hello.Release do\n  def migrate do\n{NOTES}{body}\n  end\nend\n");
    elixir_project::put(project, "lib/release.ex", &code);
}

/// The variables the last migration had. The note is taken away: secrets
/// are in it.
fn its_variables(data: &Path) -> BTreeMap<String, String> {
    let note = data.join("variables");
    let all = text(&note);
    std::fs::remove_file(note).unwrap();
    all.split('\0')
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// `[runtime] migrate`: a function of the real release, through
/// `openseat-release eval` (EL5).
#[test]
fn a_plug_application_migrates_its_data() {
    let Some(found) = elixir_toolchain("a_plug_application_migrates_its_data") else {
        return;
    };
    let shared = shared_tmp();
    let world = World::start(&found);
    let project = world.project();
    let file = project.join("openseat.toml");
    let more = "\n[runtime]\nmigrate = \"Hello.Release.migrate\"\n\n\
                [launch]\nenv = { COLOUR = \"red\" }\n";
    std::fs::write(&file, text(&file) + more).unwrap();
    // An instance says that it started: an application that `eval` starts
    // would say it too.
    let application = project.join("lib/application.ex");
    let start = "  def start(_type, _arguments) do\n";
    let says = format!(
        "{start}    order = Path.join(System.fetch_env!(\"OPENSEAT_DATA_DIR\"), \"order\")\n    \
         File.write!(order, \"instance\\n\", [:append])\n"
    );
    std::fs::write(&application, replaced(&text(&application), start, &says)).unwrap();

    // The first deployment: it runs once, before the first instance.
    migrates(
        &project,
        "    File.write!(table, \"one\\n\")\n    IO.puts(\"migration 1 made the table\")",
    );
    let first = world.cli(&project, &["deploy"], None);
    let said = "migration 1 made the table";
    assert_eq!(first.all().matches(said).count(), 1, "{}", first.all());
    let data = world.layout.space_data(world.space());
    assert_eq!(text(&data.join("order")), "migrate\ninstance\n");
    assert_eq!(text(&data.join("table")), "one\n");
    let had = its_variables(&data);
    let one = world.serving();
    let pids = processes(one.id.as_str());
    let instance = variables(pids[0]);
    assert_eq!(had["COLOUR"], "red");
    assert_eq!(had["SECRET_KEY_BASE"].len(), 64);
    assert!(had["SECRET_KEY_BASE"] == instance["SECRET_KEY_BASE"]);
    assert_eq!(had["RELEASE_COMMAND"], "eval");
    assert!(!had.contains_key("OPENSEAT_SOCKET"));
    world.nothing_is_left_of(&had["RELEASE_TMP"]);

    // With a secret, which the next migrations have too.
    let secret = format!("not-a-real-key-{}", one.id);
    let set = ["secrets", "set", "API_KEY", "--space", SPACE];
    let asked = Instant::now();
    world.cli(&project, &set, Some(&secret));
    world.ended_in_order(&one, asked);
    let two = world.serving();
    let run_dir = world.run_dir(&two);

    // The second version's migration raises.
    migrates(
        &project,
        "    IO.puts(\"migration 2 begins\")\n    raise \"no such column: colour\"",
    );
    let refused = world.refused(&project);
    for part in [
        "deploy.migration_failed",
        "migration 2 begins",
        "no such column: colour",
        "The previous version is still active.",
    ] {
        assert!(refused.contains(part), "no `{part}` in\n{refused}");
    }
    let had = its_variables(&data);
    assert!(had["API_KEY"] == secret);
    world.nothing_is_left_of(&had["RELEASE_TMP"]);
    assert_eq!(world.get("/"), "hello");
    assert_eq!(world.serving().id, two.id);

    // The third finds what the first one wrote. It goes on when the test
    // has looked at it, while the version before serves.
    migrates(
        &project,
        r#"    IO.puts("migration 3 found #{File.read!(table)}")
    File.write!(table, "three\n", [:append])
    go = Path.join(data, "go")
    Enum.find(1..1200, fn _ -> File.exists?(go) || (Process.sleep(50) && false) end) || raise "no go""#,
    );
    let hello = project.join("lib/hello.ex");
    let code = replaced(&text(&hello), "Greeting.hello()}", "\"hello three\"}");
    std::fs::write(&hello, code).unwrap();
    let settings = || tree(&run_dir.join("release"));
    let untouched = settings();
    assert_eq!(settings_in(&run_dir.join("release")).len(), 1);
    let before = processes(two.id.as_str());
    let (third, had, asked) = std::thread::scope(|scope| {
        let deploy = scope.spawn(|| world.cli(&project, &["deploy"], None));
        within(Duration::from_secs(180), "the third migration", || {
            assert!(!deploy.is_finished(), "the deployment ended before it");
            data.join("variables").exists().then_some(())
        });
        let had = its_variables(&data);
        both_run_apart(&world, &two, &before, &had);
        assert_eq!(settings(), untouched, "the instance's own settings");
        let asked = Instant::now();
        std::fs::write(data.join("go"), "").unwrap();
        (deploy.join().unwrap(), had, asked)
    });
    assert!(
        third.all().contains("migration 3 found one"),
        "{}",
        third.all()
    );
    world.nothing_is_left_of(&had["RELEASE_TMP"]);
    world.ended_in_order(&two, asked);
    assert_eq!(world.get("/"), "hello three");
    let three = world.serving();
    assert_eq!(text(&data.join("table")), "one\nthree\n");
    assert_eq!(
        text(&data.join("order")),
        "migrate\ninstance\ninstance\nmigrate\nmigrate\ninstance\n"
    );
    // The secret is in the settings of the instance alone.
    let release_tmp = world.run_dir(&three).join("release");
    let settings = settings_in(&release_tmp);
    assert_eq!(files_with(world.hub.dir.path(), &secret), settings);
    assert_eq!(left_in_shared_tmp(&shared, &secret), Vec::<PathBuf>::new());

    // The fourth is cancelled from the command line while it migrates.
    migrates(&project, "    Process.sleep(:infinity)");
    let begun = world.cli(&project, &["deploy", "--detach", "--json"], None);
    let begun: serde_json::Value = serde_json::from_str(&begun.stdout).unwrap();
    let id = begun["id"].as_str().unwrap();
    within(Duration::from_secs(180), "the fourth migration", || {
        data.join("variables").exists().then_some(())
    });
    let had = its_variables(&data);
    let cancelled = world.cli(&project, &["deploy", "--cancel", id], None);
    for part in [
        "is being stopped",
        "It was migrating the database: a part of the changes may",
    ] {
        assert!(cancelled.stdout.contains(part), "{}", cancelled.all());
    }
    world.nothing_is_left_of(&had["RELEASE_TMP"]);
    within(Duration::from_secs(20), "the end of the deployment", || {
        let again = world.cli(&project, &["deploy", "--cancel", id], None);
        again.stdout.contains("is cancelled.").then_some(())
    });
    assert_eq!(world.get("/"), "hello three");
    assert_eq!(world.serving().id, three.id);

    let asked = Instant::now();
    let delete = ["delete", "--space", SPACE, "--yes"];
    world.cli(&project, &delete, None);
    world.ended_in_order(&three, asked);
}

/// A migration with the variables `had` runs beside `instance`, whose
/// processes were `before`: each has its own directory and cookie, no node
/// of Erlang is there to reach the other, and the instance answers.
fn both_run_apart(
    world: &World,
    instance: &Instance,
    before: &[u32],
    had: &BTreeMap<String, String>,
) {
    let release_tmp = &had["RELEASE_TMP"];
    let migration = processes_with("RELEASE_TMP", release_tmp);
    assert!(!migration.is_empty());
    assert_eq!(processes(instance.id.as_str()), before);
    assert!(migration.iter().all(|pid| !before.contains(pid)));
    let its = variables(before[0]);
    for name in ["RELEASE_TMP", "RELEASE_COOKIE", "RELEASE_ROOT"] {
        assert!(!had[name].is_empty(), "{name}");
        assert!(had[name] != its[name], "both have one {name}");
    }
    assert_eq!(mode(Path::new(release_tmp)), 0o700);
    assert_eq!(had["RELEASE_DISTRIBUTION"], "none");
    let inodes = sockets(&migration);
    for table in ["tcp", "tcp6", "udp", "udp6"] {
        let open = lines_of(table, 9, &inodes);
        assert!(open.is_empty(), "{table}: {open:?}");
    }
    for _ in 0..5 {
        assert_eq!(world.get("/"), "hello");
    }
    let now = world.serving();
    assert_eq!((&now.id, now.version), (&instance.id, 1));
}

/// The files with settings a release wrote, which are all that is in its
/// directory.
fn settings_in(release_tmp: &Path) -> Vec<PathBuf> {
    let files: Vec<PathBuf> = entries(release_tmp)
        .into_iter()
        .map(|(path, _)| path)
        .filter(|path| path != release_tmp)
        .collect();
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("hello-0.1.0-") && name.ends_with(".runtime.config"),
            "{files:?}"
        );
    }
    files
}

/// The environment of an instance: the release says where it runs from.
fn environment(pids: &[u32]) -> PathBuf {
    PathBuf::from(&variables(pids[0])["RELEASE_ROOT"])
}

/// It listens on `OPENSEAT_SOCKET`, and its processes have no socket of the
/// network: no port for the pages, and none for other Erlang nodes.
fn listens_on_its_socket_alone(pids: &[u32], run_dir: &Path) {
    let inodes = sockets(pids);
    let socket = run_dir.join("s").display().to_string();
    let unix = lines_of("unix", 6, &inodes);
    assert!(
        unix.iter()
            .any(|line| line.ends_with(&format!(" {socket}"))),
        "{unix:?}"
    );
    for table in ["tcp", "tcp6", "udp", "udp6"] {
        let open = lines_of(table, 9, &inodes);
        assert!(open.is_empty(), "{table}: {open:?}");
    }
}

/// The variables that the Hub gives a release are what the application reads.
fn its_variables_reach_it(world: &World, pids: &[u32], run_dir: &Path) {
    let path = |name: &str| run_dir.join(name).display().to_string();
    for (name, value) in [
        ("PHX_HOST", world.host()),
        ("PHX_SERVER", "true".to_owned()),
        ("RELEASE_DISTRIBUTION", "none".to_owned()),
        ("ERL_CRASH_DUMP_BYTES", "0".to_owned()),
        ("LANG", "C.UTF-8".to_owned()),
        ("OPENSEAT_SOCKET", path("s")),
        ("RELEASE_TMP", path("release")),
    ] {
        assert_eq!(world.get(&format!("/value/{name}")), value, "{name}");
    }
    let names = world.get("/env");
    let names: BTreeSet<&str> = names.lines().collect();
    for name in [
        "OPENSEAT_INSTANCE",
        "OPENSEAT_URL",
        "PATH",
        "SECRET_KEY_BASE",
    ] {
        assert!(names.contains(name), "no {name} in {names:?}");
    }
    // Nothing of the Hub's own variables, nor of the build's.
    for name in ["OPENSEAT_TEST_ELIXIR", "MIX_HOME", "SSL_CERT_FILE"] {
        assert!(!names.contains(name), "{name} in {names:?}");
    }
    assert!(!variables(pids[0]).contains_key("OPENSEAT_TEST_ELIXIR"));
}
