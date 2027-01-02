//! A registry of three crates, a project that needs them, and a runner whose
//! builds have a cache. The runner stands in for a sandbox: every build sees
//! its directories at the same two paths while a phase runs, and the Hub has
//! them at their own places between the phases.

#![allow(dead_code)]

use super::tls_stand_in::stand_in_with;
use super::toolchain::TestToolchain;
use openseat_exec::backend::{BoxFuture, Interpreter};
use openseat_exec::env::cargo_lock::CargoRegistry;
use openseat_exec::env::{
    BuildCache, BuildJob, BuildOutcome, BuildRunner, BuildSettings, CachePlaces, CacheScope,
    EnvBuilder, Flag, LocalRunner,
};
use openseat_types::config::CacheStrategy;
use openseat_types::error::{Error, Result};
use openseat_types::id::{BuildId, SpaceId, UserId};
use openseat_types::paths::Layout;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const GIT_URL: &str = "https://git.example.test/gitdep";

pub fn sum(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The cache of one person: the same in every call.
pub fn cache() -> Option<BuildCache> {
    static PERSON: OnceLock<UserId> = OnceLock::new();
    let person = *PERSON.get_or_init(UserId::new);
    BuildCache::of(CacheScope::of(CacheStrategy::Curated, Some(person), 1))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Runs a command that must succeed, and gives its output.
fn run(command: &mut Command) -> String {
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The source of a crate: `one`, which has a build script that looks at all
/// of its files, `two`, and `winonly`, which no build here compiles.
pub fn krate(dir: &Path, name: &str) {
    write(
        &dir.join("Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    );
    write(
        &dir.join("src/lib.rs"),
        &format!("pub const NAME: &str = \"{name}\";\n"),
    );
    if name == "one" {
        write(
            &dir.join("build.rs"),
            "fn main() { println!(\"cargo:rerun-if-changed=src\"); }\n",
        );
    }
}

pub struct Registry {
    pub tmp: tempfile::TempDir,
    /// The paths the registry was asked for.
    pub asked: Arc<Mutex<Vec<String>>>,
    /// The crate that the registry does not serve.
    pub gone: Arc<Mutex<Option<String>>>,
    port: u16,
    sums: Vec<(String, String)>,
}

impl Registry {
    pub async fn start() -> Registry {
        Registry::start_with(None).await
    }

    /// With a token, a request without it is answered 401.
    pub async fn start_with(token: Option<String>) -> Registry {
        let tmp = tempfile::tempdir().unwrap();
        let mut crates = Vec::new();
        for name in ["one", "two", "winonly"] {
            let parent = tmp.path().join("made");
            krate(&parent.join(format!("{name}-0.1.0")), name);
            let packed = tmp.path().join(format!("{name}.crate"));
            run(Command::new("tar")
                .arg("-czf")
                .arg(&packed)
                .arg("-C")
                .arg(&parent)
                // No entry for a directory, as Cargo packs.
                .args(["--no-recursion"])
                .args(
                    ["Cargo.toml", "src/lib.rs", "build.rs"]
                        .iter()
                        .map(|file| format!("{name}-0.1.0/{file}"))
                        .filter(|file| parent.join(file).exists()),
                ));
            crates.push((name.to_owned(), std::fs::read(&packed).unwrap()));
        }
        let sums = crates
            .iter()
            .map(|(name, bytes)| (name.clone(), sum(bytes)))
            .collect();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let gone: Arc<Mutex<Option<String>>> = Arc::default();
        let (seen, missing) = (Arc::clone(&asked), Arc::clone(&gone));
        let (authority, port) = stand_in_with(move |port| {
            Arc::new(move |head: &str| {
                let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
                seen.lock().unwrap().push(path.clone());
                if let Some(token) = &token {
                    let given = head.lines().find_map(|line| {
                        let (name, value) = line.split_once(": ")?;
                        name.eq_ignore_ascii_case("authorization").then(|| value.trim())
                    });
                    if given != Some(token.as_str()) {
                        return (
                            "401 Unauthorized".to_owned(),
                            vec![(
                                "WWW-Authenticate".to_owned(),
                                "Cargo login_url=\"https://localhost/login\"".to_owned(),
                            )],
                            Vec::new(),
                        );
                    }
                }
                let ok = |body: Vec<u8>| ("200 OK".to_owned(), Vec::new(), body);
                let none = || ("404 Not Found".to_owned(), Vec::new(), Vec::new());
                if path == "/corp/config.json" {
                    return ok(format!(
                        "{{\"dl\":\"https://localhost:{port}/dl/{{crate}}/{{version}}/download\",\"api\":null,\"auth-required\":{}}}",
                        token.is_some()
                    )
                    .into_bytes());
                }
                let Some((name, bytes)) = crates
                    .iter()
                    .find(|(name, _)| path.contains(&format!("/{name}")))
                else {
                    return none();
                };
                if path.starts_with("/dl/") {
                    if missing.lock().unwrap().as_ref() == Some(name) {
                        return none();
                    }
                    return ok(bytes.clone());
                }
                ok(format!(
                    "{{\"name\":\"{name}\",\"vers\":\"0.1.0\",\"deps\":[],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":false}}\n",
                    sum(bytes)
                )
                .into_bytes())
            })
        })
        .await;
        std::fs::write(tmp.path().join("ca.pem"), authority).unwrap();
        Registry {
            tmp,
            asked,
            gone,
            port,
            sums,
        }
    }

    fn index(&self) -> String {
        format!("sparse+https://localhost:{}/corp/", self.port)
    }

    pub fn change_source(&self, text: &str) {
        let bundle = self.tmp.path().join("bundle");
        let git = if bundle.join("with-git").exists() {
            " gitdep"
        } else {
            ""
        };
        let named = if git.is_empty() {
            ""
        } else {
            "use gitdep as _;\n"
        };
        write(
            &bundle.join("src/main.rs"),
            &format!(
                "{named}fn main() {{\n    println!(\"{{}} {{}}{git} {{}}\", one::NAME, two::NAME, [\"{text}\"].concat());\n}}\n"
            ),
        );
    }

    /// A project with the three crates; `build` is its build script, if it
    /// has one.
    pub fn project(&self, build: &str) -> PathBuf {
        self.make(build, None)
    }

    pub fn vendored_project(&self) -> PathBuf {
        let bundle = self.make("", None);
        for (name, sum) in &self.sums {
            let dir = bundle.join("vendor").join(name);
            krate(&dir, name);
            write(
                &dir.join(".cargo-checksum.json"),
                &format!("{{\"files\":{{}},\"package\":\"{sum}\"}}"),
            );
        }
        bundle
    }

    /// The project with a git dependency besides. `git` is led from its
    /// `https` address to a repository of this machine.
    pub fn project_with_git(&self) -> PathBuf {
        self.project_with_git_of(|repository| krate(repository, "gitdep"))
    }

    /// The same, with the dependency that `make` writes.
    pub fn project_with_git_of(&self, make: impl FnOnce(&Path)) -> PathBuf {
        let repository = self.tmp.path().join("gitdep");
        make(&repository);
        let git = |args: &[&str]| {
            run(Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
                .args(args))
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        self.make("", Some(&git(&["rev-parse", "HEAD"])))
    }

    fn make(&self, build: &str, git: Option<&str>) -> PathBuf {
        let bundle = self.tmp.path().join("bundle");
        let (mut needs, mut names, mut locked) = (String::new(), String::new(), String::new());
        if let Some(commit) = git {
            needs = format!("gitdep = {{ git = \"{GIT_URL}\", rev = \"{commit}\" }}\n");
            names = " \"gitdep\",\n".to_owned();
            locked = format!(
                "[[package]]\nname = \"gitdep\"\nversion = \"0.1.0\"\nsource = \"git+{GIT_URL}?rev={commit}#{commit}\"\n\n"
            );
            write(&bundle.join("with-git"), "");
        }
        write(
            &bundle.join("Cargo.toml"),
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n\
                 [dependencies]\none = {{ version = \"0.1\", registry = \"corp\" }}\n\
                 two = {{ version = \"0.1\", registry = \"corp\" }}\n{needs}\n\
                 [target.'cfg(windows)'.dependencies]\nwinonly = {{ version = \"0.1\", registry = \"corp\" }}\n"
            ),
        );
        let index = self.index();
        for (name, sum) in &self.sums {
            locked.push_str(&format!(
                "[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\nsource = \"{index}\"\nchecksum = \"{sum}\"\n\n"
            ));
        }
        write(
            &bundle.join("Cargo.lock"),
            &format!(
                "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n{names} \"one\",\n \"two\",\n \"winonly\",\n]\n\n{}\n",
                locked.trim_end()
            ),
        );
        if !build.is_empty() {
            write(&bundle.join("build.rs"), build);
        }
        self.change_source("1");
        bundle
    }

    pub fn builder(&self, toolchain: &TestToolchain) -> EnvBuilder {
        self.builder_with(toolchain, |_| {})
    }

    pub fn builder_with(
        &self,
        toolchain: &TestToolchain,
        change: impl FnOnce(&mut BuildSettings),
    ) -> EnvBuilder {
        let at = |name: &str| self.tmp.path().join(name);
        let env = [("SSL_CERT_FILE", at("ca.pem").display().to_string())];
        let mut settings = BuildSettings {
            extra_env: env.map(|(name, value)| (name.to_owned(), value)).into(),
            ..self.settings(toolchain, false)
        };
        change(&mut settings);
        EnvBuilder::new(Layout::new(at("data"), at("run")), settings)
    }

    /// The settings of builds that use the registry. `token` is whether the
    /// fetch is shown one.
    pub fn settings(&self, toolchain: &TestToolchain, token: bool) -> BuildSettings {
        BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            cargo_registries: vec![CargoRegistry {
                name: "corp".into(),
                index: self.index(),
                token,
            }],
            // 443, as on a server: the Git dependency's address is on it.
            proxy_ports: vec![443, self.port],
            allowed_hosts: vec!["localhost".into(), "git.example.test".into()],
            timeout: Duration::from_secs(300),
            ..BuildSettings::default()
        }
    }
}

/// The runner with a cache.
pub struct Cached {
    layout: Layout,
    /// What every build sees: `scratch` and `crates` beneath it.
    seen: PathBuf,
    /// The `target` directory of the last build that said it lasts.
    target: PathBuf,
    /// Every build is of one space.
    pub space: SpaceId,
    /// The registry credentials each fetch was given.
    pub fetches: Mutex<Vec<Vec<String>>>,
    pub no_places: Option<Error>,
    pub no_crates: Option<Error>,
    /// Whether the compile never ends, and that it has begun.
    pub hangs: Option<Arc<tokio::sync::Notify>>,
    /// Has the next build say that its project is copied, and wait, before it
    /// takes the kept `target` directory.
    pub waits: Mutex<Option<[Arc<tokio::sync::Notify>; 2]>>,
}

impl Cached {
    pub fn new(registry: &Registry) -> Cached {
        let at = |name: &str| registry.tmp.path().join(name);
        std::fs::create_dir(at("seen")).unwrap();
        Cached {
            layout: Layout::new(at("data"), at("run")),
            seen: at("seen"),
            target: at("kept-target"),
            space: SpaceId::new(),
            fetches: Mutex::default(),
            no_places: None,
            no_crates: None,
            hangs: None,
            waits: Mutex::default(),
        }
    }

    pub fn kept(&self) -> bool {
        self.target.exists()
    }

    /// Sets the times of everything in the kept `target` directory.
    pub fn date_kept(&self, time: std::time::SystemTime) {
        fn set(path: &Path, time: std::time::SystemTime) {
            if path.is_dir() {
                for entry in std::fs::read_dir(path).unwrap() {
                    set(&entry.unwrap().path(), time);
                }
            }
            let file = std::fs::File::open(path).unwrap();
            file.set_modified(time).unwrap();
        }
        set(&self.target, time);
    }

    fn pairs(&self, job: &BuildJob) -> Vec<(PathBuf, PathBuf)> {
        let mut pairs = Vec::new();
        if let Some(cache) = &job.cache {
            pairs.push((self.layout.build(job.build_id), self.seen.join("scratch")));
            if let Some(crates) = &cache.crates {
                assert_eq!(*crates, self.layout.cargo_crates(job.build_id));
                pairs.push((crates.clone(), self.seen.join("crates")));
            }
        }
        pairs
    }

    /// Has the fetch take the git source from this machine.
    fn lead_git(&self, job: &mut BuildJob) {
        job.steps[0]
            .args
            .extend(["--config", "net.git-fetch-with-cli=true"].map(str::to_owned));
        let repository = self.seen.with_file_name("gitdep");
        job.env.extend(
            [
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                (
                    "GIT_CONFIG_KEY_0",
                    format!("url.file://{}.insteadOf", repository.display()),
                ),
                ("GIT_CONFIG_VALUE_0", GIT_URL.to_owned()),
            ]
            .map(|(name, value)| (name.to_owned(), value)),
        );
    }

    /// One phase, with the directories where the build sees them.
    async fn phase(&self, job: &BuildJob) -> Result<BuildOutcome> {
        let pairs = self.pairs(job);
        for (real, seen) in &pairs {
            std::fs::rename(real, seen).unwrap();
        }
        let ended = LocalRunner.run(job).await;
        for (real, seen) in &pairs {
            std::fs::rename(seen, real).unwrap();
        }
        ended
    }
}

fn copy(from: &Path, to: &Path) {
    run(Command::new("cp").arg("-a").arg(from).arg(to));
}

impl BuildRunner for Cached {
    async fn run(&self, _: &BuildJob) -> Result<BuildOutcome> {
        unreachable!()
    }

    async fn run_two_phases(
        &self,
        fetch: Option<&BuildJob>,
        compile: &BuildJob,
        close: BoxFuture<'_, Result<()>>,
    ) -> Result<BuildOutcome> {
        let waits = self.waits.lock().unwrap().take();
        if let Some([copied, go]) = waits {
            copied.notify_one();
            go.notified().await;
        }
        if let Some(fetch) = fetch {
            let start = fetch.rust.as_ref().unwrap();
            self.fetches
                .lock()
                .unwrap()
                .push(start.registry_credentials.clone());
            let mut fetch = fetch.clone();
            self.lead_git(&mut fetch);
            let ended = self.phase(&fetch).await?;
            if ended != BuildOutcome::Succeeded {
                return Ok(ended);
            }
        }
        close.await?;
        if let Some(begun) = &self.hangs {
            begun.notify_one();
            std::future::pending::<()>().await;
        }
        let target = self.layout.build(compile.build_id).join("target");
        let lasts = compile
            .cache
            .as_ref()
            .is_some_and(|cache| Flag::get(&cache.target_lasts));
        if lasts && self.target.exists() {
            let _ = std::fs::remove_dir_all(&target);
            copy(&self.target, &target);
            // As the runner of systemd does.
            let cache = compile.cache.as_ref().unwrap();
            let build = self.layout.build(compile.build_id);
            let kept = cache.target.as_ref().unwrap();
            if kept.make_ready(&build).is_ok() {
                kept.taken.set();
            } else {
                std::fs::remove_dir_all(&target).unwrap();
                std::fs::create_dir(&target).unwrap();
            }
        }
        let ended = match self.phase(compile).await? {
            BuildOutcome::Failed { step, code } => BuildOutcome::Failed {
                step: step + 1,
                code,
            },
            other => other,
        };
        let by_its_own = || {
            let target = compile
                .cache
                .as_ref()
                .and_then(|cache| cache.target.as_ref());
            target.is_some_and(|target| target.only_its_own_failed(&compile.log))
        };
        let keeps = match &ended {
            BuildOutcome::Succeeded => true,
            BuildOutcome::Failed { step: 1, code } => *code == Some(101) && by_its_own(),
            _ => false,
        };
        let taken = (compile.cache.as_ref())
            .and_then(|cache| cache.target.as_ref())
            .is_some_and(|target| target.taken.get());
        if taken && !keeps {
            let _ = std::fs::remove_dir_all(&self.target);
        }
        if lasts && keeps {
            let _ = std::fs::remove_dir_all(&self.target);
            copy(&target, &self.target);
        }
        Ok(ended)
    }

    fn keeps_secrets_from_builds(&self) -> bool {
        true
    }

    fn cache_places(&self, _: BuildId) -> BoxFuture<'_, Result<Option<CachePlaces>>> {
        let places = match &self.no_places {
            Some(e) => Err(e.clone()),
            None => Ok(Some(CachePlaces {
                scratch: self.seen.join("scratch"),
                crates: self.seen.join("crates"),
            })),
        };
        Box::pin(async { places })
    }

    fn collect_crates(&self, build: BuildId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if let Some(e) = &self.no_crates {
                return Err(e.clone());
            }
            let incoming = self.layout.cargo_incoming(build);
            std::fs::create_dir_all(&incoming).unwrap();
            let cache = self.layout.build(build).join("cargo-home/registry/cache");
            for index in std::fs::read_dir(cache).unwrap() {
                for file in std::fs::read_dir(index.unwrap().path()).unwrap() {
                    let file = file.unwrap();
                    std::fs::copy(file.path(), incoming.join(file.file_name())).unwrap();
                }
            }
            Ok(())
        })
    }
}
