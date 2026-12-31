//! Real Elixir builds on the `process` runner. The packages come from a
//! stand-in repository on this machine, so nothing needs the internet.

#[path = "support/elixir.rs"]
mod elixir;
#[path = "../../openseat-mix/tests/stand_in/mod.rs"]
mod stand_in;

use elixir::{TestElixir, elixir_toolchain};
use openseat_exec::backend::{BoxFuture, EnvironmentRef, LogSink};
use openseat_exec::env::{
    BuildJob, BuildOutcome, BuildRunner, BuildSettings, ElixirLimits, EnvBuilder, LocalRunner,
};
use openseat_types::config::{ElixirInterpreter, ElixirTool, ElixirToolName};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use stand_in::{Package, Repository};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn put(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// The files beneath `dir` with their text, sorted by path.
fn files(dir: &Path) -> Vec<(String, String)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                out.push((name.into_owned(), std::fs::read_to_string(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// A package of `elixir-packages`.
fn package(name: &str) -> Package {
    files(&fixture("elixir-packages").join(name))
        .iter()
        .fold(Package::new(name, "1.0.0"), |package, (path, text)| {
            package.file(path, text)
        })
}

/// The packages of the fixtures, each with its application.
fn packages() -> Vec<(&'static str, Package)> {
    vec![
        ("greeting", package("greeting")),
        ("tiny_erl", package("tiny_erl")),
        ("tiny_http", package("tiny_http_ex")),
    ]
}

/// The program of the fetch: beside the test programs where the workspace
/// was built, else built once for this test program.
fn mix_program() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let exe = std::env::current_exe().unwrap();
    let beside = exe
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("openseat-mix");
    if beside.is_file() {
        return beside;
    }
    BUILT
        .get_or_init(|| {
            let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("mix-build");
            let status = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
                .args(["build", "--locked", "-p", "openseat-mix"])
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .env("CARGO_TARGET_DIR", &target)
                .status()
                .expect("run `cargo build -p openseat-mix` first: cargo could not be started");
            assert!(
                status.success(),
                "openseat-mix did not build; run `cargo build -p openseat-mix` first"
            );
            target.join("debug/openseat-mix")
        })
        .clone()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.test"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A bare repository `<name>.git` with one commit of these files. Returns
/// the commit.
fn git_repository(dir: &Path, name: &str, files: &[(&str, &str)]) -> String {
    let work = dir.join(format!("{name}-work"));
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q"]);
    for (path, text) in files {
        put(&work, path, text);
    }
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "one"]);
    let work = work.to_string_lossy().into_owned();
    git(
        dir,
        &["clone", "-q", "--bare", &work, &format!("{name}.git")],
    );
    git(Path::new(&work), &["rev-parse", "HEAD"])
}

fn hex_entry(app: &str, package: &Package) -> String {
    let (name, version, sum) = (&package.name, &package.version, package.sha256());
    // Mix takes the tool that builds a package from here.
    let tool = if package.files.iter().any(|(path, _)| path == "mix.exs") {
        "mix"
    } else {
        "rebar3"
    };
    // The inner checksum is of Hex's own; nothing of a build reads it.
    format!(
        "  \"{app}\": {{:hex, :{name}, \"{version}\", \"{}\", [:{tool}], [], \"hexpm\", \"{sum}\"}},\n",
        "0".repeat(64)
    )
}

/// A server for one test: its directory, its repository and its settings.
struct Server {
    tmp: tempfile::TempDir,
    repository: Repository,
    packages: Vec<(&'static str, Package)>,
    settings: BuildSettings,
}

impl Drop for Server {
    /// A finished environment is read-only, and one release is 60 MB: it is
    /// made writable, so that the directory of the test goes.
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.tmp.path())
            .status();
    }
}

impl Server {
    fn new(found: &TestElixir) -> Server {
        Server::with(found, packages())
    }

    fn with(found: &TestElixir, packages: Vec<(&'static str, Package)>) -> Server {
        let tmp = tempfile::tempdir().unwrap();
        let archives: Vec<Package> = packages.iter().map(|(_, p)| p.clone()).collect();
        let repository = Repository::start(&archives);
        let path = format!("{}/bin:/usr/bin:/bin", found.erlang.display());
        let version = Command::new(&found.elixir)
            .arg("--short-version")
            .env_clear()
            .env("PATH", path)
            .env("LANG", "C.UTF-8")
            .output()
            .unwrap();
        let version = String::from_utf8(version.stdout).unwrap();
        let settings = BuildSettings {
            elixir: vec![ElixirInterpreter {
                version: version.trim().to_owned(),
                path: found.elixir.clone(),
                erlang: found.erlang.clone(),
                mix_home: found.mix_home.clone(),
            }],
            mix_program: mix_program(),
            hex_repository: repository.url(),
            allowed_hosts: vec!["localhost".into()],
            proxy_ports: vec![repository.port()],
            extra_env: [(
                "SSL_CERT_FILE".to_owned(),
                repository.ca_file().to_string_lossy().into_owned(),
            )]
            .into(),
            ..BuildSettings::default()
        };
        Server {
            tmp,
            repository,
            packages,
            settings,
        }
    }

    fn builder(&self) -> EnvBuilder {
        EnvBuilder::new(
            Layout::new(self.tmp.path().join("data"), self.tmp.path().join("run")),
            self.settings.clone(),
        )
    }

    /// A bundle with a fixture and a `mix.lock` of these applications.
    fn bundle(&self, name: &str, apps: &[&str]) -> PathBuf {
        let bundle = self.tmp.path().join(format!("bundle-{name}"));
        copy(&fixture(name), &bundle);
        self.lock(&bundle, apps, "");
        bundle
    }

    fn lock(&self, bundle: &Path, apps: &[&str], more: &str) {
        let entries: String = self
            .packages
            .iter()
            .filter(|(app, _)| apps.contains(app))
            .map(|(app, package)| hex_entry(app, package))
            .collect();
        put(bundle, "mix.lock", &format!("%{{\n{entries}{more}}}\n"));
    }

    /// A project of one file, `mix.exs` with these entries, and no package.
    fn small(&self, name: &str, project: &str, files: &[(&str, &str)]) -> PathBuf {
        let bundle = self.tmp.path().join(format!("bundle-{name}"));
        put(
            &bundle,
            "mix.exs",
            &format!(
                "defmodule Small.MixProject do\n  use Mix.Project\n  def project, do: \
                 [app: :small, version: \"0.1.0\"{project}]\nend\n"
            ),
        );
        for (path, text) in files {
            put(&bundle, path, text);
        }
        self.lock(&bundle, &[], "");
        bundle
    }

    async fn build(
        &self,
        plan: &EnvironmentPlan,
        bundle: &Path,
        runner: &impl BuildRunner,
    ) -> (Result<EnvironmentRef>, String) {
        let builder = self.builder();
        let spec = builder.plan(plan, bundle, SpaceId::new()).unwrap();
        let (sink, lines) = LogSink::collect();
        let built = builder.prepare(spec, sink, runner).await;
        let log = lines.lock().unwrap().join("\n");
        // Whatever the end, the scratch directory goes.
        let left = std::fs::read_dir(self.tmp.path().join("data/builds"))
            .map_or(0, |entries| entries.count());
        assert_eq!(left, 0, "a scratch directory was left");
        (built, log)
    }

    async fn built(&self, plan: &EnvironmentPlan, bundle: &Path) -> (EnvironmentRef, String) {
        let (built, log) = self.build(plan, bundle, &LocalRunner).await;
        match built {
            Ok(built) => (built, log),
            Err(e) => panic!("{e}\n{log}"),
        }
    }

    async fn failed(&self, plan: &EnvironmentPlan, bundle: &Path) -> Error {
        let (built, log) = self.build(plan, bundle, &LocalRunner).await;
        match built {
            Ok(_) => panic!("it was built\n{log}"),
            Err(e) => e,
        }
    }
}

fn plan(release: Option<&str>, assets: Option<&str>) -> EnvironmentPlan {
    EnvironmentPlan::ElixirMix {
        lockfile: "mix.lock".into(),
        elixir: None,
        tool_versions: None,
        release: release.map(str::to_owned),
        assets: assets.map(str::to_owned),
    }
}

/// A started release, as an instance is started: `openseat-release start`
/// with a socket and only the variables given.
struct Started {
    dir: tempfile::TempDir,
    child: std::process::Child,
}

impl Started {
    fn start(environment: &Path, variables: &[(&str, &str)]) -> Started {
        let dir = tempfile::tempdir().unwrap();
        let log = std::fs::File::create(dir.path().join("log")).unwrap();
        let child = Command::new(environment.join("bin/openseat-release"))
            .arg("start")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", dir.path())
            .env("RELEASE_TMP", dir.path().join("release"))
            .env("RELEASE_DISTRIBUTION", "none")
            .env("OPENSEAT_SOCKET", dir.path().join("socket"))
            .envs(variables.iter().copied())
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .process_group(0)
            .spawn()
            .unwrap();
        Started { dir, child }
    }

    /// The body of `GET <path>`, with the first answer waited for.
    fn get(&mut self, path: &str) -> String {
        let socket = self.dir.path().join("socket");
        let since = Instant::now();
        let mut stream = loop {
            match UnixStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(e) => {
                    let ended = self.child.try_wait().unwrap();
                    assert!(
                        ended.is_none() && since.elapsed() < Duration::from_secs(60),
                        "the release does not answer ({e}, {ended:?}):\n{}",
                        std::fs::read_to_string(self.dir.path().join("log")).unwrap()
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{path}: {answer}");
        body.to_owned()
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-9", "--", &format!("-{}", self.child.id())])
            .status();
        let _ = self.child.wait();
    }
}

/// The lines the Hub writes name no place of the Hub or of the toolchain.
fn names_no_path(log: &str) {
    for line in log.lines().filter(|l| {
        ["restore ", "fetch ", "compile ", "release ", "$ "]
            .iter()
            .any(|p| l.starts_with(p))
    }) {
        assert!(!line.contains('/'), "a path: {line}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plug_project_builds_offline_and_starts() {
    let Some(found) = elixir_toolchain("a_plug_project_builds_offline_and_starts") else {
        return;
    };
    let server = Server::new(&found);
    let bundle = server.bundle("elixir-plug", &[]);
    let repositories = server.tmp.path().join("git");
    let commit = git_repository(
        &repositories,
        "icons",
        &[("optimized/a.svg", "<svg/>"), ("other/b.svg", "not needed")],
    );
    server.repository.serve_git(&repositories, true);
    // Erlang's part names another version than the one that is listed.
    put(&bundle, ".tool-versions", "elixir 1.18.0\nerlang 11.2\n");
    server.lock(
        &bundle,
        &["greeting", "tiny_erl", "tiny_http"],
        &format!(
            "  \"icons\": {{:git, \"https://localhost/git/icons.git\", \"{commit}\", \
             [tag: \"v1\", sparse: \"optimized\", depth: 1]}},\n"
        ),
    );
    let runner = Looking::at(&server.repository);
    let (built, log) = server.build(&plan(None, None), &bundle, &runner).await;
    let built = built.unwrap_or_else(|e| panic!("{e}\n{log}"));
    assert!(!built.reused);
    for line in [
        "restore  elixir_mix: Elixir 1.",
        "warning: `.tool-versions` names Erlang 11.2",
        "fetch    4 packages from localhost",
        "compile  network closed",
        "$ elixir -S mix deps.compile",
        "$ elixir -S mix release --no-deps-check --path ",
        "peak scratch ",
    ] {
        assert!(log.contains(line), "no `{line}` in\n{log}");
    }
    names_no_path(&log);
    // The toolchain is not needed any more: Erlang is in the release.
    let mut app = Started::start(&built.path, &[("SECRET_KEY_BASE", "x")]);
    assert_eq!(app.get("/"), "hello");
    assert_eq!(app.get("/icon"), "<svg/>");
    assert!(app.get("/otp").parse::<u32>().is_ok());
    assert_eq!(app.get("/built-for"), "prod");
    assert_eq!(app.get("/env/SECRET_KEY_BASE"), "set");
    assert_eq!(app.get("/env/OPENSEAT_TEST_ELIXIR"), "not set");
}

/// `mix.lock` and the release are at the root; the assets and the server are
/// in an application beneath `apps/`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_umbrella_project_builds_its_release() {
    let Some(found) = elixir_toolchain("an_umbrella_project_builds_its_release") else {
        return;
    };
    let mut server = Server::new(&found);
    let bundle = server.bundle("elixir-umbrella", &["greeting", "tiny_http"]);
    // Two scripts stand for the tools: they say what they were given.
    for (name, version) in [
        (ElixirToolName::Esbuild, "0.25.4"),
        (ElixirToolName::Tailwind, "4.3.3"),
    ] {
        let path = server.tmp.path().join(format!("{name}-{version}"));
        std::fs::write(&path, format!("#!/bin/sh\necho \"{name} {version} $*\"\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        server.settings.elixir_tools.push(ElixirTool {
            name,
            version: version.into(),
            path,
        });
    }
    let (built, log) = server
        .built(&plan(None, Some("assets.deploy")), &bundle)
        .await;
    assert!(
        log.contains("$ elixir -S mix do deps.loadpaths --no-deps-check + assets.deploy"),
        "{log}"
    );
    names_no_path(&log);
    let mut app = Started::start(&built.path, &[]);
    assert_eq!(app.get("/"), "hello from the umbrella");
    assert_eq!(
        app.get("/static/esbuild.txt"),
        "esbuild 0.25.4 assets/app.js\n"
    );
    assert_eq!(
        app.get("/static/tailwind.txt"),
        "tailwind 4.3.3 assets/app.js\n"
    );
}

/// What the runner below saw.
#[derive(Clone, Debug, Default)]
struct Seen {
    /// The files `ran-*` of the project after the fetch alone.
    ran_in_fetch: Vec<String>,
    /// And after the compile.
    ran: Vec<String>,
    /// The packages that were there after the fetch.
    deps: Vec<String>,
    /// Whether the proxy answered: during the fetch phase, and after it.
    proxy_open: bool,
    proxy_open_after: bool,
    /// What the repository was asked for by the end of the fetch.
    requests: usize,
}

/// `LocalRunner`, which looks at the project between the phases.
///
/// A lockfile may name a Git address on port 443 alone, and a test cannot
/// listen there. So the fetch is given the port of the stand-in, and what
/// `git` wrote down of the address is put right again.
struct Looking<'a> {
    repository: &'a Repository,
    seen: Arc<Mutex<Seen>>,
}

impl Looking<'_> {
    fn at(repository: &Repository) -> Looking<'_> {
        Looking {
            repository,
            seen: Arc::default(),
        }
    }
}

fn replace(file: &Path, from: &str, to: &str) {
    if let Ok(text) = std::fs::read_to_string(file) {
        std::fs::write(file, text.replace(from, to)).unwrap();
    }
}

fn names(dir: &Path, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(prefix))
        .collect();
    names.sort();
    names
}

impl BuildRunner for Looking<'_> {
    async fn run(&self, job: &BuildJob) -> Result<BuildOutcome> {
        LocalRunner.run(job).await
    }

    async fn run_two_phases(
        &self,
        fetch: Option<&BuildJob>,
        compile: &BuildJob,
        close: BoxFuture<'_, Result<()>>,
    ) -> Result<BuildOutcome> {
        let fetch = fetch.expect("a fetch phase");
        let answers = || std::net::TcpStream::connect(("127.0.0.1", fetch.proxy_port)).is_ok();
        let (named, real) = (
            "https://localhost/git/",
            format!("{}/git/", self.repository.url()),
        );
        replace(&fetch.workdir.with_file_name("fetch.json"), named, &real);
        assert_eq!(LocalRunner.run(fetch).await?, BuildOutcome::Succeeded);
        let config = fetch.workdir.join("deps/icons/.git/config");
        replace(&config, &real, named);
        // The hostile project is told where the proxy was.
        let addresses = fetch.workdir.join("addresses");
        if let Ok(text) = std::fs::read_to_string(&addresses) {
            let proxy = format!("{text}proxy 127.0.0.1 {}\n", fetch.proxy_port);
            std::fs::write(&addresses, proxy).unwrap();
        }
        let mut seen = Seen {
            ran_in_fetch: names(&fetch.workdir, "ran-"),
            deps: names(&fetch.workdir.join("deps"), ""),
            proxy_open: answers(),
            requests: self.repository.requests().len(),
            ..Seen::default()
        };
        close.await?;
        seen.proxy_open_after = answers();
        let nothing = Box::pin(async { Ok(()) });
        let ended = LocalRunner.run_two_phases(None, compile, nothing).await;
        seen.ran = names(&fetch.workdir, "ran-");
        *self.seen.lock().unwrap() = seen;
        ended
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_project_code_runs_before_the_network_is_closed() {
    let Some(found) = elixir_toolchain("no_project_code_runs_before_the_network_is_closed") else {
        return;
    };
    let server = Server::new(&found);
    let bundle = server.bundle("elixir-hostile", &["greeting"]);
    put(&bundle, "addresses", "");
    let runner = Looking::at(&server.repository);
    let (built, log) = server.build(&plan(None, None), &bundle, &runner).await;
    built.unwrap_or_else(|e| panic!("{e}\n{log}"));
    let seen = runner.seen.lock().unwrap().clone();
    assert_eq!(seen.ran_in_fetch, Vec::<String>::new());
    assert_eq!(seen.deps, ["greeting"]);
    assert!(seen.proxy_open && !seen.proxy_open_after, "{seen:?}");
    // The project does run its code, in each command of the compile.
    assert_eq!(seen.ran, ["ran-compile", "ran-deps.compile", "ran-release"]);
    assert_eq!(server.repository.requests().len(), seen.requests);
    let (before, after) = log.split_once("compile  network closed").unwrap();
    assert!(!before.contains("hostile:"), "{log}");
    assert!(
        after.contains("hostile: run in the compiler: done"),
        "{log}"
    );
    assert!(!after.contains("CONNECT"), "{log}");
}

/// The hostile project looks for what it should not reach. This runner has
/// no sandbox: what a build of it gets is held here to what the Hub hands
/// it, no proxy and no variable. That the network and the Hub's files are
/// out of reach is the sandbox's, and is tested with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hostile_project_reaches_nothing() {
    let Some(found) = elixir_toolchain("a_hostile_project_reaches_nothing") else {
        return;
    };
    let mut server = Server::new(&found);
    // Variables of the operator's that would change the commands.
    for name in [
        "ERL_FLAGS",
        "MIX_EXS",
        "HEX_MIRROR",
        "https_proxy",
        "GIT_DIR",
    ] {
        let wrong = "/nonexistent".to_owned();
        server.settings.extra_env.insert(name.to_owned(), wrong);
    }
    let bundle = server.bundle("elixir-hostile", &["greeting"]);
    // Something that does answer, so that a refusal means something.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    put(
        &bundle,
        "addresses",
        &format!("listener 127.0.0.1 {port}\n"),
    );
    let runner = Looking::at(&server.repository);
    let (built, log) = server.build(&plan(None, None), &bundle, &runner).await;
    built.unwrap_or_else(|e| panic!("{e}\n{log}"));
    let count = |line: &str| log.lines().filter(|l| *l == line).count();
    for what in [
        "find the proxy",
        "connect to the proxy",
        "read a variable of the Hub",
    ] {
        assert_eq!(count(&format!("hostile: {what}: refused")), 3, "{log}");
        assert_eq!(count(&format!("hostile: {what}: done")), 0, "{log}");
    }
    // Without a sandbox the project does connect to what listens: the refusal
    // above is the proxy's end, not the end of the network.
    assert_eq!(count("hostile: connect to the listener: done"), 3, "{log}");
    // The other attempts were made, and nothing is said here of their end.
    for what in [
        "read the Hub's secrets",
        "read the Hub's spaces",
        "write the home of Mix",
    ] {
        assert!(log.contains(&format!("hostile: {what}: ")), "{what}\n{log}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_project_is_not_built_twice() {
    let Some(found) = elixir_toolchain("the_same_project_is_not_built_twice") else {
        return;
    };
    let server = Server::new(&found);
    let bundle = server.small("twice", "", &[]);
    let builder = server.builder();
    let space = SpaceId::new();
    let prepare = async |bundle: &Path| {
        let spec = builder.plan(&plan(None, None), bundle, space).unwrap();
        let (sink, lines) = LogSink::collect();
        let built = builder.prepare(spec, sink, &LocalRunner).await.unwrap();
        let log = lines.lock().unwrap().join("\n");
        (built, log)
    };
    let (first, log) = prepare(&bundle).await;
    assert!(!first.reused);
    assert!(
        log.contains("fetch    none: `mix.lock` names no package"),
        "{log}"
    );
    // Another bundle with the same files, and one with what is left out.
    let again = server.tmp.path().join("again");
    copy(&bundle, &again);
    put(&again, "_build/prod/x", "old");
    put(&again, "deps/x/mix.exs", "old");
    let (second, _) = prepare(&again).await;
    assert!(second.reused);
    assert_eq!(second.path, first.path);
    assert_eq!(builder.builds_run(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_step_says_what_to_change() {
    let Some(found) = elixir_toolchain("a_failed_step_says_what_to_change") else {
        return;
    };
    // A package that is built as `rustler_precompiled` builds, and one with
    // C code on a server without a compiler.
    let of = |name: &str, body: &str| {
        Package::new(name, "1.0.0")
            .file(
                "mix.exs",
                &format!(
                    "defmodule P.MixProject do\n  use Mix.Project\n  def project, do: \
                     [app: :{name}, version: \"1.0.0\"]\nend\n"
                ),
            )
            .file("lib/p.ex", body)
    };
    let server = Server::with(
        &found,
        vec![
            (
                "quick",
                of(
                    "quick",
                    "defmodule Quick do\n  raise \"Error while downloading precompiled NIF: \
                     :nxdomain.\\n\\nYou can force the project to build from scratch with:\\n\\n    \
                     config :rustler_precompiled, :force_build, quick: true\"\nend\n",
                ),
            ),
            (
                "native",
                of(
                    "native",
                    "defmodule Native do\n  {_, 0} = System.shell(\"PATH=/nonexistent; cc -c x.c\", \
                     into: IO.stream())\nend\n",
                ),
            ),
        ],
    );
    let says = async |plan: &EnvironmentPlan, bundle: &Path, all: &[&str]| {
        let e = server.failed(plan, bundle).await;
        assert_eq!(e.code, ErrorCode::RestorePackageBuildFailed, "{e}");
        for text in all {
            assert!(e.message.contains(text), "no `{text}` in\n{}", e.message);
        }
    };

    // Mix's own last lines.
    let wrong = [(
        "lib/small.ex",
        "defmodule Small do\n  def a, do: missing()\nend\n",
    )];
    let bundle = server.small("wrong", "", &wrong);
    says(
        &plan(None, None),
        &bundle,
        &[
            "`mix compile`",
            "undefined function missing/0",
            "lib/small.ex:2",
        ],
    )
    .await;

    // The words of the package `tailwind` when its file is not there.
    let bundle = server.small(
        "tailwind",
        ", aliases: [assets: fn _ -> raise \"Couldn't fetch https://github.com/tailwindlabs/tailwindcss/releases/download/v4.9.9/tailwindcss-linux-x64: nxdomain\" end]",
        &[],
    );
    says(
        &plan(None, Some("assets")),
        &bundle,
        &["`tailwind` 4.9.9", "`[[elixir.tools]]`"],
    )
    .await;
    says(
        &plan(None, Some("assets.deploy")),
        &bundle,
        &["`assets.deploy`", "`[runtime] assets`"],
    )
    .await;

    for (app, texts) in [
        (
            "quick",
            ["`quick`", "`rustler_precompiled`", "not supported"],
        ),
        ("native", ["`native`", "C compiler", "`cc`"]),
    ] {
        let deps = format!(", deps: [{{:{app}, \"~> 1.0\"}}]");
        let bundle = server.small(app, &deps, &[]);
        server.lock(&bundle, &[app], "");
        says(&plan(None, None), &bundle, &texts).await;
    }

    // The release is chosen by the project's settings.
    let bundle = server.small("several", ", releases: [one: [], two: []]", &[]);
    says(&plan(None, None), &bundle, &["`[runtime] release`"]).await;
    says(
        &plan(Some("three"), None),
        &bundle,
        &["`three`", "[:one, :two]"],
    )
    .await;
}

/// The processes that have `text` among their arguments.
fn processes_with(text: &str) -> usize {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|entry| {
            std::fs::read(entry.path().join("cmdline"))
                .is_ok_and(|line| line.split(|b| *b == 0).any(|arg| arg == text.as_bytes()))
        })
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_elixir_build_passes_its_limits_and_is_stopped() {
    let Some(found) = elixir_toolchain("an_elixir_build_passes_its_limits_and_is_stopped") else {
        return;
    };
    let mut server = Server::new(&found);
    // Another, so that the two builds, which mostly wait, run at once.
    let mut second = Server::new(&found);
    // Erlang starts a program in a session of its own; it must end as well.
    let marked = format!("{}.77", 600 + std::process::id());
    let waits = format!("System.cmd(\"sleep\", [\"{marked}\"])\n");
    // The marker says that the limit came while the project's code ran. The
    // limit leaves a loaded machine time to get there.
    let marker = server.tmp.path().join("waits");
    let marks = format!("File.write!({:?}, \"\")\n", marker.to_str().unwrap());
    let slow = server.small("slow", "", &[("lib/small.ex", &format!("{marks}{waits}"))]);
    server.settings.elixir_limits = ElixirLimits {
        timeout: Duration::from_secs(30),
        ..ElixirLimits::default()
    };
    let writes = "File.write!(\"large\", :binary.copy(<<1>>, 64 * 1024 * 1024))\n";
    let large = second.small(
        "large",
        "",
        &[("lib/small.ex", &format!("{writes}{waits}"))],
    );
    second.settings.elixir_limits = ElixirLimits {
        disk: 32 << 20,
        ..ElixirLimits::default()
    };
    let plan = plan(None, None);
    let ((slow, slow_log), (large, large_log)) = tokio::join!(
        server.build(&plan, &slow, &LocalRunner),
        second.build(&plan, &large, &LocalRunner),
    );

    let e = slow.unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreTimeout, "{e}");
    assert!(e.message.contains("builds.elixir.timeout"), "{e}");
    assert!(marker.exists(), "the compile was not reached\n{slow_log}");
    let e = large.unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreDiskLimit, "{e}");
    assert!(e.message.contains("builds.elixir.disk"), "{e}");
    assert!(
        large_log.contains("(builds.elixir.disk); it is stopped"),
        "{large_log}"
    );
    let since = Instant::now();
    while processes_with(&marked) > 0 {
        assert!(since.elapsed() < Duration::from_secs(5), "one was left");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The deployment was cancelled while the project compiled: neither its
/// processes nor its scratch directory stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_build_leaves_nothing() {
    let Some(found) = elixir_toolchain("a_cancelled_build_leaves_nothing") else {
        return;
    };
    let server = Server::new(&found);
    let marker = server.tmp.path().join("waits");
    let marked = format!("{}.78", 600 + std::process::id());
    let code = format!(
        "File.write!({:?}, \"\")\nSystem.cmd(\"sleep\", [\"{marked}\"])\n",
        marker.to_str().unwrap()
    );
    let bundle = server.small("cancelled", "", &[("lib/small.ex", &code)]);
    let builder = server.builder();
    let spec = builder
        .plan(&plan(None, None), &bundle, SpaceId::new())
        .unwrap();
    let build = tokio::spawn(async move {
        builder
            .prepare(spec, LogSink::discard(), &LocalRunner)
            .await
            .map(|_| ())
    });
    let since = Instant::now();
    while !marker.exists() || processes_with(&marked) == 0 {
        assert!(!build.is_finished() && since.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let builds = server.tmp.path().join("data/builds");
    assert_eq!(names(&builds, "").len(), 1);
    build.abort();
    assert!(build.await.unwrap_err().is_cancelled());
    let since = Instant::now();
    while processes_with(&marked) > 0 || !names(&builds, "").is_empty() {
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "left: {:?}",
            names(&builds, "")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_without_its_own_program_says_so() {
    let Some(found) = elixir_toolchain("a_hub_without_its_own_program_says_so") else {
        return;
    };
    let mut server = Server::new(&found);
    server.settings.mix_program = server.tmp.path().join("openseat-mix");
    let bundle = server.bundle("elixir-hostile", &["greeting"]);
    let e = server.failed(&plan(None, None), &bundle).await;
    assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
    assert!(
        e.message
            .contains("installation of the Hub is not complete"),
        "{e}"
    );
}
