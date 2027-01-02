//! Tests of the reuse of `target` between builds, with a stand-in helper that
//! keeps directories by space and slot as the helper does.

use super::helper_client::fake_helper::FakeHelper;
use super::protocol::{HelperErrorCode, Outcome, Reply, Request, RustCache, RustPhase};
use super::*;
use crate::env::rust_cargo::{Selection, target_slot};
use crate::env::toolchain::tests::fake_toolchain;
use crate::env::{BuildCache, CacheScope, Flag, JobCache, JobTarget, Libc, Platform};
use openseat_types::config::CacheStrategy;
use openseat_types::helper_protocol::DISK_LIMIT_STATUS;
use openseat_types::id::{BuildId, UserId};
use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

const LOCK: &str = "version = 3\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";

/// How a compile unit ends, and what it writes to the log of its build.
#[derive(Clone, Copy)]
struct End {
    state: UnitState,
    status: Option<i32>,
    oom: bool,
    says: &'static str,
}

const GOOD: End = End {
    state: UnitState::Exited,
    status: None,
    oom: false,
    says: "",
};

const fn failed(status: i32, says: &'static str) -> End {
    End {
        state: UnitState::Failed,
        status: Some(status),
        oom: false,
        says,
    }
}

/// What the stand-in helper knows.
#[derive(Default)]
struct Known {
    kept: HashSet<(SpaceId, String)>,
    units: std::collections::HashMap<String, UnitInfo>,
    /// The ends of the next compile units; then they are good.
    ends: VecDeque<End>,
    /// How far ahead the times of a directory are that is taken.
    ahead: Duration,
    /// Takes that move the directory and then give no valid answer, and
    /// preparations that are refused.
    lost_takes: u32,
    bad_prepares: u32,
    /// How long the requests take that walk a build's files.
    slow: Duration,
    /// Whether a directory is kept without a valid answer.
    lost_keeps: bool,
    /// For each preparation, whether what was kept was there, and then whether
    /// the project was newer.
    prepared: Vec<Option<bool>>,
}

struct World {
    tmp: tempfile::TempDir,
    layout: Layout,
    helper: FakeHelper,
    known: Arc<Mutex<Known>>,
    backend: SystemdBackend,
    /// The generation of every space.
    generation: Arc<AtomicU64>,
    /// Whether a clearing comes while the next compile runs.
    clears: Arc<std::sync::atomic::AtomicBool>,
    space: SpaceId,
    person: UserId,
}

impl World {
    fn new() -> World {
        World::speaking(u32::MAX)
    }

    fn speaking(newest: u32) -> World {
        let tmp = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(tmp.path().join("data"), tmp.path().join("run"));
        let known: Arc<Mutex<Known>> = Arc::default();
        let generation = Arc::new(AtomicU64::new(1));
        let clears = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (state, data) = (Arc::clone(&known), layout.clone());
        let (raise, clear) = (Arc::clone(&generation), Arc::clone(&clears));
        let helper = FakeHelper::speaking(
            Arc::new(move |request| {
                let mut known = state.lock().unwrap();
                if matches!(
                    &request.operation,
                    Operation::StartBuild { rust: Some(rust), .. } if rust.phase == RustPhase::Compile
                ) && clear.swap(false, Ordering::SeqCst)
                {
                    raise.fetch_add(1, Ordering::SeqCst);
                }
                answer(&mut known, &data, request)
            }),
            newest,
        );
        let toolchain = tmp.path().join("toolchain");
        fake_toolchain(&toolchain, "1.97.0");
        let settings = BuildSettings {
            rust: vec![crate::backend::Interpreter {
                version: "1.97.0".into(),
                path: toolchain.join("bin/cargo"),
            }],
            ..BuildSettings::default()
        };
        let now = Arc::clone(&generation);
        let backend =
            SystemdBackend::new(layout.clone(), HelperClient::new(&helper.socket), settings)
                .with_still_current(Arc::new(move |_, generation| {
                    let now = Arc::clone(&now);
                    Box::pin(async move { now.load(Ordering::SeqCst) == generation })
                }));
        World {
            tmp,
            layout,
            helper,
            known,
            backend,
            generation,
            clears,
            space: SpaceId::new(),
            person: UserId::new(),
        }
    }

    fn cache_of(&self, person: Option<UserId>) -> Option<BuildCache> {
        let generation = self.generation.load(Ordering::SeqCst);
        BuildCache::of(CacheScope::of(CacheStrategy::Curated, person, generation))
    }

    /// Builds a project of one file, which `source` is, so that each call with
    /// another text is another environment. `vendor` names a directory of it.
    async fn build(
        &self,
        source: &str,
        vendor: Option<&str>,
        cache: Option<BuildCache>,
    ) -> (Result<EnvironmentRef>, String) {
        let bundle = self.tmp.path().join("bundle");
        std::fs::create_dir_all(bundle.join("vendor")).unwrap();
        for (name, text) in [
            ("Cargo.toml", "[package]\nname = \"app\"\n"),
            ("Cargo.lock", LOCK),
            ("main.rs", source),
            ("vendor/a", "a"),
        ] {
            std::fs::write(bundle.join(name), text).unwrap();
        }
        let plan = EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: None,
            bin: "app".into(),
            features: vec![],
            default_features: true,
            profile: "release".into(),
            rust: None,
            vendor: vendor.map(str::to_owned),
        };
        let spec = self
            .backend
            .env_builder()
            .plan_with_cache(&plan, &bundle, self.space, cache)
            .unwrap();
        let (sink, lines) = LogSink::collect();
        let built = self.backend.prepare(spec, sink).await;
        let log = lines.lock().unwrap().join("\n");
        (built, log)
    }

    /// The operations sent since the last call, without the questions.
    fn sent(&self) -> Vec<&'static str> {
        let sent = std::mem::take(&mut *self.helper.requests.lock().unwrap());
        sent.iter()
            .map(|r| r.operation.name())
            .filter(|name| !["list", "unit_status", "stop"].contains(name))
            .collect()
    }

    fn ends(&self, ends: &[End]) {
        self.known.lock().unwrap().ends = ends.iter().copied().collect();
    }

    fn kept(&self) -> usize {
        self.known.lock().unwrap().kept.len()
    }
}

/// What the helper does, on directories that are all the Hub's.
fn answer(known: &mut Known, layout: &Layout, request: &Request) -> Outcome {
    let reply = |reply| Outcome::Ok { reply };
    if matches!(
        request.operation.name(),
        "prepare_build" | "keep_target" | "finish_build" | "remove_build"
    ) {
        // Or the client's own clock would stand still with it.
        tokio::task::block_in_place(|| std::thread::sleep(known.slow));
    }
    match &request.operation {
        Operation::List => reply(Reply::Units { units: Vec::new() }),
        Operation::TakeTarget {
            build_id,
            space_id,
            slot,
        } => {
            let moved = known.kept.remove(&(*space_id, slot.clone()));
            if moved {
                let target = layout.build(*build_id).join("target");
                std::fs::write(target.join("kept"), vec![1u8; 2 << 20]).unwrap();
                let file = std::fs::File::open(target.join("kept")).unwrap();
                file.set_modified(SystemTime::now() + known.ahead).unwrap();
            }
            if known.lost_takes > 0 {
                known.lost_takes -= 1;
                return reply(Reply::Done);
            }
            reply(Reply::Target { moved })
        }
        Operation::PrepareBuild { build_id, .. } => {
            let build = layout.build(*build_id);
            let time = |name: &str| std::fs::metadata(build.join(name))?.modified();
            let kept = time("target/kept").ok();
            let newer = kept.map(|kept| {
                ["project", "project/main.rs"]
                    .iter()
                    .all(|name| time(name).unwrap() > kept)
            });
            known.prepared.push(newer);
            if known.bad_prepares > 0 {
                known.bad_prepares -= 1;
                return Outcome::Error {
                    code: HelperErrorCode::Refused,
                    message: "the tree is refused".into(),
                };
            }
            reply(Reply::Done)
        }
        Operation::KeepTarget { space_id, slot, .. } => {
            let moved = known.kept.insert((*space_id, slot.clone()));
            if known.lost_keeps {
                return reply(Reply::Done);
            }
            reply(Reply::Target { moved })
        }
        Operation::StartBuild { build_id, rust, .. } => {
            let fetch = rust.as_ref().is_some_and(|r| r.phase == RustPhase::Fetch);
            let end = if fetch {
                GOOD
            } else {
                known.ends.pop_front().unwrap_or(GOOD)
            };
            if !end.says.is_empty() {
                let log = crate::logs::build_log(layout, *build_id);
                crate::logs::append_line(&log, end.says).unwrap();
            }
            let unit = Layout::prefix(layout).build_unit(*build_id);
            let info = UnitInfo {
                unit: unit.clone(),
                state: end.state,
                exit_code: end.status,
                signal: None,
                oom_killed: end.oom,
            };
            known.units.insert(unit, info);
            reply(Reply::Done)
        }
        Operation::UnitStatus { unit } => match known.units.get(unit) {
            Some(info) => reply(Reply::Unit { unit: info.clone() }),
            None => Outcome::Error {
                code: HelperErrorCode::NotFound,
                message: "no such unit".into(),
            },
        },
        Operation::RemoveBuild { build_id, .. } => {
            let _ = std::fs::remove_dir_all(layout.build(*build_id));
            reply(Reply::Done)
        }
        Operation::FinishBuild {
            build_id,
            environment_key,
        } => {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::remove_dir_all(layout.build(*build_id));
            let env = layout.environment(environment_key);
            std::fs::create_dir_all(env.join("bin")).unwrap();
            std::fs::write(env.join("bin/app"), "program").unwrap();
            std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o555)).unwrap();
            reply(Reply::Done)
        }
        _ => reply(Reply::Done),
    }
}

const BUILT: [&str; 3] = ["prepare_build", "start_build", "finish_build"];
const BUILT_AND_KEPT: [&str; 5] = [
    "take_target",
    "prepare_build",
    "start_build",
    "keep_target",
    "finish_build",
];

fn selection() -> Selection {
    Selection {
        package: None,
        bin: "app".into(),
        features: vec!["a".into(), "b".into()],
        default_features: true,
        profile: "release".into(),
    }
}

/// Everything that makes what an earlier build left wrong, or another
/// person's, leads to another slot; what does not is in the same one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_directory_never_leaves_its_space_scope_or_generation() {
    let world = World::new();
    fake_toolchain(&world.tmp.path().join("other"), "1.97.0");
    let probe = |dir: &str| {
        crate::env::toolchain::probe(&world.tmp.path().join(dir).join("bin/cargo")).unwrap()
    };
    let platform = Platform {
        os: "ubuntu".into(),
        os_version: "24.04".into(),
        arch: "x86_64".into(),
        libc: Some(Libc {
            name: "glibc".into(),
            version: "2.39".into(),
        }),
    };
    let of = |person, generation| CacheScope::of(CacheStrategy::Curated, person, generation);
    let (me, toolchain) = (of(Some(world.person), 1), probe("toolchain"));
    let first = target_slot(&me, &toolchain, &selection(), &platform, None);
    assert!(openseat_types::helper_protocol::is_target_slot(&first));
    let changed = |change: &dyn Fn(&mut Selection)| {
        let mut selection = selection();
        change(&mut selection);
        target_slot(&me, &toolchain, &selection, &platform, None)
    };
    let on = |change: &dyn Fn(&mut Platform)| {
        let mut platform = platform.clone();
        change(&mut platform);
        target_slot(&me, &toolchain, &selection(), &platform, None)
    };
    let scoped = |scope| target_slot(&scope, &toolchain, &selection(), &platform, None);
    let newer = crate::env::toolchain::Toolchain {
        verbose: toolchain.verbose.replace("1.97.0", "1.98.0"),
        ..toolchain.clone()
    };
    let with = |toolchain| target_slot(&me, toolchain, &selection(), &platform, None);
    let vendored = |digest| target_slot(&me, &toolchain, &selection(), &platform, Some(digest));
    let others = [
        scoped(of(Some(UserId::new()), 1)),
        scoped(of(Some(world.person), 2)),
        scoped(of(None, 1)),
        scoped(CacheScope::none()),
        with(&probe("other")),
        with(&newer),
        changed(&|s| s.profile = "dev".into()),
        changed(&|s| s.features = vec!["a".into()]),
        changed(&|s| s.features = vec!["ab".into()]),
        changed(&|s| s.default_features = false),
        on(&|p| p.os_version = "26.04".into()),
        on(&|p| p.arch = "aarch64".into()),
        on(&|p| p.libc.as_mut().unwrap().version = "2.41".into()),
        on(&|p| p.libc = None),
        vendored("a"),
        vendored("b"),
    ];
    let different: HashSet<&String> = others.iter().chain([&first]).collect();
    assert_eq!(different.len(), others.len() + 1);
    for same in [
        changed(&|s| s.bin = "other".into()),
        changed(&|s| s.package = Some("p".into())),
        changed(&|s| s.features = vec!["b".into(), "a".into(), "b".into()]),
    ] {
        assert_eq!(same, first);
    }

    // The next build of the same person in the same space has it.
    let mine = || world.cache_of(Some(world.person));
    let (built, log) = world.build("1", None, mine()).await;
    built.unwrap();
    assert!(log.contains("cache    none: first build"), "{log}");
    assert_eq!(world.sent(), BUILT_AND_KEPT);
    let (built, log) = world.build("2", None, mine()).await;
    built.unwrap();
    assert!(log.contains("cache    target of 2 MiB taken"), "{log}");
    assert_eq!((world.sent(), world.kept()), (BUILT_AND_KEPT.into(), 1));
    // Every request names the space the build is for.
    let (built, _) = world.build("3", None, mine()).await;
    built.unwrap();
    for request in world.helper.requests.lock().unwrap().iter() {
        if let Operation::TakeTarget { space_id, .. } | Operation::KeepTarget { space_id, .. } =
            &request.operation
        {
            assert_eq!(*space_id, world.space);
        }
    }
    world.sent();
    // Another person, and the same one after a clearing, have none.
    let (built, log) = world
        .build("4", None, world.cache_of(Some(UserId::new())))
        .await;
    built.unwrap();
    assert!(log.contains("cache    none: first build"), "{log}");
    world.generation.fetch_add(1, Ordering::SeqCst);
    let (built, log) = world.build("5", None, mine()).await;
    built.unwrap();
    assert!(log.contains("cache    none: first build"), "{log}");
    world.sent();
    // Nobody signed in: the helper is asked for none and given none.
    let (built, log) = world.build("6", None, world.cache_of(None)).await;
    built.unwrap();
    assert!(!log.contains("cache    "), "{log}");
    assert_eq!(world.sent(), BUILT);
}

/// What the helper is told of the cache, and not without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_cache_the_requests_are_as_before() {
    let world = World::new();
    let caches = |world: &World| -> Vec<(u32, Option<RustCache>)> {
        let requests = world.helper.requests.lock().unwrap();
        (requests.iter())
            .filter_map(|r| match &r.operation {
                Operation::StartBuild {
                    rust: Some(rust), ..
                } => Some((r.version, rust.cache)),
                _ => None,
            })
            .collect()
    };
    // Without a registry's crates the fetch still asks the proxy.
    let (built, log) = world.build("1", Some("vendor"), None).await;
    built.unwrap();
    assert!(
        !log.contains("cache    ") && !log.contains("store    "),
        "{log}"
    );
    assert_eq!(caches(&world), [(7, None)]);
    assert_eq!(world.sent(), BUILT);
    let mine = || world.cache_of(Some(world.person));
    for (source, vendor, cache) in [
        ("2", Some("vendor"), RustCache::Scratch),
        ("3", None, RustCache::ScratchAndCrates),
    ] {
        let (built, _) = world.build(source, vendor, mine()).await;
        built.unwrap();
        assert_eq!(caches(&world), [(11, Some(cache))]);
        assert_eq!(world.sent(), BUILT_AND_KEPT);
    }
}

const TYPING_ERROR: &str = "error: could not compile `app` (bin \"app\") due to 1 previous error";

fn reuse_job(world: &World) -> BuildJob {
    let build_id = BuildId::new();
    let lasts = Flag::default();
    lasts.set();
    let log = crate::logs::build_log(&world.layout, build_id);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    for dir in ["target", "project"] {
        std::fs::create_dir_all(world.layout.build(build_id).join(dir)).unwrap();
    }
    std::fs::write(world.layout.build(build_id).join("project/main.rs"), "").unwrap();
    std::fs::write(&log, "").unwrap();
    BuildJob {
        build_id,
        kind: EnvKind::RustCargo,
        environment_key: "c".repeat(64),
        interpreter: "/opt/rust/1.97.0/bin/cargo".into(),
        proxy_port: 0,
        steps: Vec::new(),
        env: std::collections::BTreeMap::new(),
        workdir: world.layout.data_dir().to_path_buf(),
        log,
        timeout: Duration::from_secs(2),
        extra: Vec::new(),
        bundle: None,
        disk_limit: None,
        watch: None,
        cache: Some(JobCache {
            crates: None,
            target_lasts: lasts,
            target: Some(JobTarget {
                space: world.space,
                slot: "5e".repeat(32),
                generation: 1,
                own: std::sync::Arc::new(["app".to_owned()].into()),
                log_from: 0,
                fixed: None,
                taken: Flag::default(),
                spoiled: Flag::default(),
            }),
        }),
        rust: Some(openseat_types::helper_protocol::RustStart {
            phase: RustPhase::Compile,
            toolchain_dir: "/opt/rust/1.97.0".into(),
            host: "x86_64-unknown-linux-gnu".into(),
            package: None,
            bin: "app".into(),
            features: Vec::new(),
            default_features: true,
            profile: "release".into(),
            registry_credentials: Vec::new(),
            cache: Some(RustCache::Scratch),
        }),
        elixir: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_compile_that_ended_by_itself_keeps_its_target() {
    let world = World::new();
    let runner = world.backend.build_runner();
    let removed = [
        "take_target",
        "prepare_build",
        "start_build",
        "remove_build",
    ];
    let hangs = End {
        state: UnitState::Activating,
        ..GOOD
    };
    let oom = End {
        oom: true,
        ..failed(137, "")
    };
    for (end, outcome) in [
        // Not a status of Cargo: something else ended the unit.
        (
            failed(1, ""),
            BuildOutcome::Failed {
                step: 1,
                code: Some(1),
            },
        ),
        (oom, BuildOutcome::OutOfMemory { step: 1 }),
        (
            failed(i32::from(DISK_LIMIT_STATUS), ""),
            BuildOutcome::DiskLimit { step: 1 },
        ),
        (hangs, BuildOutcome::TimedOut),
    ] {
        world.ends(&[end]);
        let job = reuse_job(&world);
        let close = Box::pin(async { Ok(()) });
        let ended = runner.run_two_phases(None, &job, close).await.unwrap();
        assert_eq!(ended, outcome);
        assert_eq!((world.sent(), world.kept()), (removed.into(), 0));
    }
    // A close that is refused.
    let job = reuse_job(&world);
    let close = Box::pin(async { Err(Error::new(ErrorCode::RestorePackageBuildFailed, "no")) });
    runner.run_two_phases(None, &job, close).await.unwrap_err();
    assert_eq!(
        world.sent(),
        ["take_target", "prepare_build", "remove_build"]
    );
    // A build whose own crates were not the store's.
    let mut job = reuse_job(&world);
    job.cache.as_mut().unwrap().target_lasts = Flag::default();
    let close = Box::pin(async { Ok(()) });
    runner.run_two_phases(None, &job, close).await.unwrap();
    assert_eq!(
        (world.sent().contains(&"keep_target"), world.kept()),
        (false, 0)
    );
    // One that Cargo ended for another crate than the project's own, or
    // without naming one, does not (D28).
    for says in [
        "",
        "error: could not compile `dep` (lib) due to 1 previous error",
        "error: could not compile `app` (lib)\nerror: could not compile `dep` (lib)",
        "error: could not compile `app` (lib)\n\
         error: failed to run custom build command for `dep v0.1.0 (registry+https://x)`",
    ] {
        world.ends(&[failed(101, says)]);
        let job = reuse_job(&world);
        let close = Box::pin(async { Ok(()) });
        runner.run_two_phases(None, &job, close).await.unwrap();
        assert_eq!((world.sent(), world.kept()), (removed.into(), 0), "{says}");
    }
    // One with an error in the source keeps it (D25), after the same question.
    let error = failed(101, TYPING_ERROR);
    for (generation, kept) in [(2, 0), (1, 1)] {
        world.generation.store(generation, Ordering::SeqCst);
        world.ends(&[error]);
        let job = reuse_job(&world);
        let close = Box::pin(async { Ok(()) });
        let ended = runner.run_two_phases(None, &job, close).await.unwrap();
        let code = Some(101);
        assert_eq!(ended, BuildOutcome::Failed { step: 1, code });
        let mut sent = removed.to_vec();
        if kept == 1 {
            sent.insert(3, "keep_target");
        }
        assert_eq!((world.sent(), world.kept()), (sent, kept));
    }
    // And the one that succeeds.
    let job = reuse_job(&world);
    let close = Box::pin(async { Ok(()) });
    runner.run_two_phases(None, &job, close).await.unwrap();
    assert_eq!((world.sent(), world.kept()), (BUILT_AND_KEPT.into(), 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clearing_during_a_build_wins() {
    let world = World::new();
    let mine = || world.cache_of(Some(world.person));
    world.build("1", None, mine()).await.0.unwrap();
    world.sent();
    // It comes after the directory was taken.
    world.clears.store(true, Ordering::SeqCst);
    world.build("2", None, mine()).await.0.unwrap();
    assert_eq!(
        world.sent(),
        [
            "take_target",
            "prepare_build",
            "start_build",
            "finish_build"
        ]
    );
    assert_eq!(world.kept(), 0);
    // Nobody to ask, and no answer, are "no".
    for ask in [
        None,
        Some(Arc::new(|_, _| {
            Box::pin(std::future::pending::<bool>()) as crate::backend::BoxFuture<'static, bool>
        }) as StillCurrent),
    ] {
        let runner = HelperRunner {
            still_current: ask,
            ..world.backend.build_runner()
        };
        let job = reuse_job(&world);
        let close = Box::pin(async { Ok(()) });
        runner.run_two_phases(None, &job, close).await.unwrap();
        assert!(!world.sent().contains(&"keep_target"));
    }
}

/// What was kept is older than the project before Cargo sees it, or is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_project_is_made_newer_than_what_it_takes() {
    let world = World::new();
    let mine = || world.cache_of(Some(world.person));
    let hour = Duration::from_secs(3600);
    world.build("1", None, mine()).await.0.unwrap();
    for (ahead, prepared, says) in [
        (hour, Some(true), "cache    target of 2 MiB taken"),
        (72 * hour, None, "cache    none: what was kept is not used"),
    ] {
        world.sent();
        {
            let mut known = world.known.lock().unwrap();
            known.ahead = ahead;
            known.prepared.clear();
        }
        let (built, log) = world.build(says, None, mine()).await;
        built.unwrap();
        assert!(log.contains(says), "{log}");
        assert_eq!(world.known.lock().unwrap().prepared, [prepared]);
        assert_eq!(world.sent(), BUILT_AND_KEPT);
    }
}

/// Work on many files may take longer than other requests, and a directory that
/// cannot be kept fails no build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_work_on_a_target_fails_no_build() {
    let world = World::new();
    let client = HelperClient::new(&world.helper.socket).with_timeout(Duration::from_secs(1));
    let runner = HelperRunner {
        client: client.into(),
        ..world.backend.build_runner()
    };
    for (end, lost_keeps, last) in [
        (GOOD, false, "finish_build"),
        (GOOD, true, "finish_build"),
        (failed(101, TYPING_ERROR), true, "remove_build"),
    ] {
        world.ends(&[end]);
        {
            let mut known = world.known.lock().unwrap();
            known.slow = Duration::from_millis(1500);
            known.lost_keeps = lost_keeps;
        }
        let job = BuildJob {
            timeout: Duration::from_secs(60),
            ..reuse_job(&world)
        };
        let close = Box::pin(async { Ok(()) });
        let ended = runner.run_two_phases(None, &job, close).await.unwrap();
        assert_eq!(ended == BuildOutcome::Succeeded, last == "finish_build");
        let mut sent = BUILT_AND_KEPT;
        sent[4] = last;
        assert_eq!(world.sent(), sent);
        // It is done, and not only asked for.
        let tried = world.layout.build(job.build_id);
        assert!(!tried.exists());
    }
}

/// A build that is cancelled while the helper works on its files: the removal
/// waits for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_removal_of_a_cancelled_build_waits_for_the_helper() {
    let world = World::new();
    let client = HelperClient::new(&world.helper.socket).with_timeout(Duration::from_secs(1));
    let runner = HelperRunner {
        client: client.into(),
        ..world.backend.build_runner()
    };
    let job = reuse_job(&world);
    world.known.lock().unwrap().slow = Duration::from_millis(1500);
    let key = "c".repeat(64);
    runner.discard(&key, job.build_id).await.unwrap();
    assert_eq!(world.sent(), ["remove_build"]);
    assert!(!world.layout.build(job.build_id).exists());
}

/// A build that cannot begin for what it took is made without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_that_cannot_begin_with_what_it_took_begins_without() {
    let world = World::new();
    let mine = || world.cache_of(Some(world.person));
    for lost in [false, true] {
        world
            .build(&format!("{lost}"), Some("vendor"), mine())
            .await
            .0
            .unwrap();
        world.sent();
        {
            let mut known = world.known.lock().unwrap();
            known.prepared.clear();
            known.lost_takes = u32::from(lost);
            known.bad_prepares = u32::from(!lost);
        }
        let (built, log) = world
            .build(&format!("{lost} 2"), Some("vendor"), mine())
            .await;
        built.unwrap_or_else(|e| panic!("{e}\n{log}"));
        assert!(
            log.contains("it is made once more without the cache"),
            "{log}"
        );
        let mut sent = vec!["take_target", "prepare_build", "remove_build"];
        if lost {
            sent.remove(1);
        }
        sent.extend(BUILT);
        assert_eq!(world.sent(), sent);
        assert_eq!(world.known.lock().unwrap().prepared.last(), Some(&None));
    }
    // One that took nothing is not tried again.
    world.known.lock().unwrap().kept.clear();
    world.known.lock().unwrap().bad_prepares = 1;
    world
        .build("last", Some("vendor"), mine())
        .await
        .0
        .unwrap_err();
    assert_eq!(world.sent()[..2], ["take_target", "prepare_build"]);
    assert!(!world.sent().contains(&"start_build"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_helper_builds_without_the_cache_and_says_so() {
    let world = World::speaking(10);
    let mine = world.cache_of(Some(world.person));
    let (built, log) = world.build("1", Some("vendor"), mine).await;
    built.unwrap();
    let said: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("store    ") || line.starts_with("cache    "))
        .collect();
    assert_eq!(said.len(), 1, "{log}");
    assert!(
        said[0].contains("openseat-helper is of an earlier release"),
        "{log}"
    );
    for request in world.helper.requests.lock().unwrap().iter() {
        let list = matches!(request.operation, Operation::List);
        assert!(list || request.version <= 7, "{request:?}");
    }
    assert_eq!(world.sent(), BUILT);
}

/// A build that may have failed for its cache is made once more without.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disk_limit_with_a_taken_target_is_tried_once_without() {
    let world = World::new();
    let mine = || world.cache_of(Some(world.person));
    let full = failed(i32::from(DISK_LIMIT_STATUS), "");
    let twice = [
        "take_target",
        "prepare_build",
        "start_build",
        "remove_build",
        "prepare_build",
        "start_build",
    ];
    let again = |last: &'static str| {
        let mut sent = twice.to_vec();
        sent.push(last);
        sent
    };
    world.build("1", Some("vendor"), mine()).await.0.unwrap();
    world.sent();
    world.ends(&[full]);
    let (built, log) = world.build("2", Some("vendor"), mine()).await;
    built.unwrap();
    assert!(
        log.contains(
            "cache    the build ended with `restore.disk_limit`; it is made once more without the \
             cache"
        ),
        "{log}"
    );
    assert_eq!(world.sent(), again("finish_build"));
    // The second try has no cache: it tells the helper so and keeps nothing.
    assert_eq!(world.kept(), 0);
    // Once alone, and not for a build that took none.
    world.build("3", Some("vendor"), mine()).await.0.unwrap();
    world.sent();
    world.ends(&[full, full]);
    let (built, _) = world.build("4", Some("vendor"), mine()).await;
    assert_eq!(built.unwrap_err().code, ErrorCode::RestoreDiskLimit);
    assert_eq!(world.sent()[..7], again("remove_build"));
    world.ends(&[full]);
    let (built, _) = world.build("5", Some("vendor"), mine()).await;
    assert_eq!(built.unwrap_err().code, ErrorCode::RestoreDiskLimit);
    let starts = world.sent().into_iter().filter(|n| *n == "start_build");
    assert_eq!(starts.count(), 1);
}

/// D23: a crate that writes into its own source finds it read-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compile_that_met_a_read_only_file_system_is_tried_once_without_the_store() {
    let world = World::new();
    let mine = || world.cache_of(Some(world.person));
    // How often a compile was started since the last call.
    let starts = |world: &World| {
        let sent = std::mem::take(&mut *world.helper.requests.lock().unwrap());
        (sent.iter())
            .filter(|r| {
                matches!(&r.operation, Operation::StartBuild { rust: Some(rust), .. }
                    if rust.phase == RustPhase::Compile)
            })
            .count()
    };
    for (n, (says, vendor, tries)) in [
        ("error: Read-only file system (os error 30)", None, 2),
        ("Os { code: 30, kind: ReadOnlyFilesystem }", None, 2),
        ("error[E0425]: cannot find value `x`", None, 1),
        // Its files are another user's, too.
        ("cp: cannot create 'x': Permission denied", None, 2),
        ("Custom: could not write (os error 13)", None, 2),
        ("Os { code: 13, kind: PermissionDenied }", None, 2),
        ("error: Permission denied", Some("vendor"), 1),
        // Without the store nothing of it is read-only.
        ("error: Read-only file system", Some("vendor"), 1),
    ]
    .into_iter()
    .enumerate()
    {
        world.ends(&[failed(101, says)]);
        let (built, log) = world.build(&format!("a{n}"), vendor, mine()).await;
        assert_eq!(starts(&world), tries, "{log}");
        assert_eq!(built.is_ok(), tries == 2, "{log}");
        assert_eq!(
            log.contains("it is made once more without the store"),
            tries == 2,
            "{log}"
        );
    }
    // The second failure is the project's.
    let end = failed(101, "Read-only file system");
    world.ends(&[end, end]);
    let (built, _) = world.build("b", None, mine()).await;
    assert_eq!(
        built.unwrap_err().code,
        ErrorCode::RestorePackageBuildFailed
    );
    assert_eq!(starts(&world), 2);
}

#[test]
fn a_size_is_said_in_one_unit() {
    for (bytes, text) in [
        (0, "0 MiB"),
        (1, "1 MiB"),
        (340 << 20, "340 MiB"),
        ((1 << 30) + (1 << 28), "1.2 GiB"),
        (20 << 30, "20.0 GiB"),
    ] {
        assert_eq!(size_text(bytes), text);
    }
}
