//! What Rust builds keep for later ones, as the deployer gives it to them,
//! clears it and removes it (RS9, V6). The fake stands for the builds: what
//! a real one does with its cache is tested with the backend.

mod common;

use common::*;
use openseat_deploy::{Asked, DeployConfig, prune_cargo_cache};
use openseat_exec::EnvironmentRef;
use openseat_exec::backend::EnvironmentSpec;
use openseat_exec::env::rust_cargo::{KEPT_TARGET, slot_generation};
use openseat_exec::env::{BuildCache, CacheScope};
use openseat_exec::set::Records;
use openseat_store::model::{Deployment, DeploymentState, EnvironmentClaimed, MoveTo, NodeId};
use openseat_store::repo::{CargoCacheRepo, EnvironmentRepo, SpaceRepo};
use openseat_types::api::deployments::DeploymentLogEvent;
use openseat_types::config::{CacheConfig, CacheStrategy};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{BuildId, SpaceId, UserId};
use openseat_types::paths::Layout;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const CARGO_TOML: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.toml");
const CARGO_LOCK: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.lock");
const MAIN_RS: &str = include_str!("../../../tests/fixtures/rust-std/src/main.rs");
const HOUR: i64 = 3_600_000;
const MIB: u64 = 1 << 20;

fn curated(max_size: &str) -> DeployConfig {
    DeployConfig {
        cache: CacheConfig {
            strategy: CacheStrategy::Curated,
            max_size: max_size.parse().unwrap(),
        },
        ..config()
    }
}

/// A signed-in person who asks.
fn by(person: UserId) -> Asked {
    Asked {
        person: Some(person),
        ..Asked::by_the_hub()
    }
}

async fn rust_space(hub: &Hub, name: &str) -> SpaceId {
    hub.deployer
        .ensure_space(&name.parse().unwrap(), "rust", None, None, hub.user)
        .await
        .unwrap()
        .0
        .id
}

/// Deploys the fixture with a comment of its own in the source.
async fn deploy(hub: &Hub, space: SpaceId, source: &str, asked: Asked) -> Deployment {
    let name = hub.store.space(space).await.unwrap().unwrap().name;
    let project = format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"rust\"\n");
    let main = format!("{MAIN_RS}\n// {source}\n");
    let files = [
        ("openseat.toml", project.as_str()),
        ("Cargo.toml", CARGO_TOML),
        ("Cargo.lock", CARGO_LOCK),
        ("src/main.rs", main.as_str()),
    ];
    let bundle = hub.upload(space, &files).await;
    let begun = hub
        .deployer
        .create_deployment_from(space, bundle, hub.user, false, None, asked)
        .await
        .unwrap();
    hub.finish(begun.id).await
}

/// As [`deploy`], and what the backend was asked to build, if anything.
async fn built(hub: &Hub, space: SpaceId, source: &str, asked: Asked) -> Option<EnvironmentSpec> {
    let before = hub.fake.prepared().len();
    let ended = deploy(hub, space, source, asked).await;
    let error = hub.deployer.deployment_error(&ended);
    assert_eq!(ended.state, DeploymentState::Succeeded, "{error:?}");
    let prepared = hub.fake.prepared();
    // One that exists is asked for too, and is found.
    let fresh = prepared.into_iter().skip(before).next_back()?;
    (hub.fake.prepared().iter())
        .filter(|spec| spec.key == fresh.key)
        .count()
        .eq(&1)
        .then_some(fresh)
}

fn cache_of(spec: &EnvironmentSpec) -> Option<BuildCache> {
    spec.rust.as_ref().unwrap().cache.clone()
}

fn scope(person: UserId, generation: u64) -> Option<BuildCache> {
    BuildCache::of(CacheScope::of(
        CacheStrategy::Curated,
        Some(person),
        generation,
    ))
}

fn nobodys() -> Option<BuildCache> {
    BuildCache::of(CacheScope::of(CacheStrategy::Curated, None, 0))
}

fn log_of(hub: &Hub, deployment: &Deployment) -> String {
    let mut text = String::new();
    for record in hub.deployer.logs().read(deployment.id, 0) {
        if let DeploymentLogEvent::Line(line) = &record.event {
            text += &format!("{}\n", line.text);
        }
    }
    text
}

fn slot_name(generation: u64, n: u32) -> String {
    format!("{generation:016x}{n:048x}")
}

/// A kept directory of `mib` MiB, as the helper leaves one.
fn slot(layout: &Layout, space: SpaceId, generation: u64, n: u32, mib: u64) -> PathBuf {
    let dir = layout.cargo_targets(space).join(slot_name(generation, n));
    std::fs::create_dir_all(dir.join("release/deps")).unwrap();
    std::fs::write(dir.join("release/deps/x"), vec![1; (mib * MIB) as usize]).unwrap();
    // The times of two directories made in one tick are the same.
    std::thread::sleep(Duration::from_millis(20));
    dir
}

fn archive_of(layout: &Layout, n: u32, mib: u64, hours_ago: u64) -> PathBuf {
    let path = layout.cargo_archives().join(format!("{n:064x}.crate"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, vec![1; (mib * MIB) as usize]).unwrap();
    aged(&path, hours_ago);
    path
}

fn aged(path: &Path, hours_ago: u64) {
    let then = SystemTime::now() - Duration::from_secs(hours_ago * 3600);
    std::fs::File::open(path)
        .unwrap()
        .set_modified(then)
        .unwrap();
}

fn wall() -> i64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_millis() as i64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unattended_deployment_uses_no_ones_cache() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    // A token made for a program, following and a rebuild name no person.
    let spec = built(&hub, space, "1", Asked::by_the_hub()).await.unwrap();
    assert_eq!(cache_of(&spec), nobodys());
    assert!(!cache_of(&spec).unwrap().keep_target);
    // And the log says why everything is compiled.
    let why = "no signed-in person asked for this build, so it compiles everything";
    let of = async |source: &str, asked: Asked| {
        let ended = deploy(&hub, space, source, asked).await;
        log_of(&hub, &ended).contains(why)
    };
    assert!(of("2", Asked::by_the_hub()).await);
    assert!(!of("2", by(hub.user)).await);
    // So a person has another environment for the same source.
    let mine = built(&hub, space, "1", by(hub.user)).await.unwrap();
    assert_eq!(cache_of(&mine), scope(hub.user, 0));
    assert!(cache_of(&mine).unwrap().keep_target);
    assert_ne!(mine.key, spec.key);
    // Without the strategy nothing is different, for anybody.
    let hub = Hub::new().await;
    let space = rust_space(&hub, "sales").await;
    let spec = built(&hub, space, "1", by(hub.user)).await.unwrap();
    assert_eq!(cache_of(&spec), None);
    assert!(built(&hub, space, "1", Asked::by_the_hub()).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_people_of_one_space_have_two_targets() {
    let hub = Hub::with(curated("1GiB")).await;
    let other = hub.user("other").await;
    let space = rust_space(&hub, "sales").await;
    let mine = built(&hub, space, "1", by(hub.user)).await.unwrap();
    let theirs = built(&hub, space, "1", by(other)).await.unwrap();
    assert_eq!(cache_of(&mine), scope(hub.user, 0));
    assert_eq!(cache_of(&theirs), scope(other, 0));
    assert_ne!(content_key(&mine), content_key(&theirs));
    // Each again finds their own.
    assert!(built(&hub, space, "1", by(hub.user)).await.is_none());
    assert!(built(&hub, space, "1", by(other)).await.is_none());
}

/// G-6: the backend could keep something, and with `none` it is asked for what
/// it was always asked for, whoever deploys.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_none_nobody_has_a_cache_and_nothing_is_built_twice() {
    let hub = Hub::new().await;
    let space = rust_space(&hub, "sales").await;
    let first = built(&hub, space, "1", by(hub.user)).await.unwrap();
    assert_eq!(cache_of(&first), None);
    let clean = Asked {
        clean_build: true,
        ..by(hub.user)
    };
    for asked in [Asked::by_the_hub(), by(UserId::new()), clean] {
        assert_eq!(built(&hub, space, "1", asked).await, None);
    }
    assert!(!hub.layout.cargo_archives().exists());
    assert!(!hub.layout.cargo_targets(space).exists());

    // The same Hub with `curated` asks for a cache: the fake can have one.
    let on = Hub::on(hub.host.clone(), curated("1GiB"));
    let cached = built(&on, space, "1", by(hub.user)).await.unwrap();
    assert_eq!(cache_of(&cached), scope(hub.user, 0));
    assert_ne!(content_key(&cached), content_key(&first));
}

/// The key without the number of its tree.
fn content_key(spec: &EnvironmentSpec) -> String {
    spec.key.split('.').next().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_build_reuses_neither_target_nor_environment() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    let mine = built(&hub, space, "1", by(hub.user)).await.unwrap();
    let clean = Asked {
        clean_build: true,
        ..by(hub.user)
    };
    let again = built(&hub, space, "1", clean).await.unwrap();
    assert_eq!(cache_of(&again), nobodys());
    assert_ne!(content_key(&again), content_key(&mine));
    // The next plain one has its cache still.
    let next = built(&hub, space, "2", by(hub.user)).await.unwrap();
    assert_eq!(cache_of(&next), scope(hub.user, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clearing_raises_the_generation_and_removes_what_was_kept() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    let other = rust_space(&hub, "other").await;
    let first = built(&hub, space, "1", by(hub.user)).await.unwrap();
    let (gone, stays) = (
        slot(&hub.layout, space, 0, 1, 2),
        slot(&hub.layout, other, 0, 1, 1),
    );
    let row = hub.store.space(space).await.unwrap().unwrap();
    let records = openseat_deploy::StoreRecords::new(hub.store.clone());
    let still = records.still_current().unwrap();
    assert!(still(space, 0).await);
    let cleared = hub
        .deployer
        .clear_cache(&row, hub.user, None)
        .await
        .unwrap();
    assert_eq!(cleared.generation, 1);
    assert!(cleared.freed_bytes >= 2 * MIB, "{cleared:?}");
    assert!(cleared.serving_from_cache);
    assert!(!gone.exists() && stays.exists());
    assert!(!cleared.deploying_from_cache);
    // What the backend asks before it keeps a directory.
    assert!(!still(space, 0).await && still(space, 1).await && still(other, 0).await);
    let event = hub.events.last("cache.cleared").unwrap();
    assert_eq!(
        (event.space_id, event.actor_id),
        (Some(space), Some(hub.user))
    );
    assert_eq!(
        event.detail,
        serde_json::json!({"generation": 1, "freed_bytes": cleared.freed_bytes})
    );
    // The same source is built anew.
    let again = built(&hub, space, "1", by(hub.user)).await.unwrap();
    assert_eq!(cache_of(&again), scope(hub.user, 1));
    assert_ne!(content_key(&again), content_key(&first));

    // The generation is raised first: when it cannot be, nothing is removed,
    // because a build that runs would keep its directory afterwards.
    let kept = slot(&hub.layout, space, 1, 1, 1);
    hub.on_the_database("DROP TABLE cargo_cache_generations")
        .await;
    let refused = hub.deployer.clear_cache(&row, hub.user, None).await;
    refused.unwrap_err();
    assert!(kept.exists());
    assert!(!still(space, 1).await, "no answer is no");
}

/// The operator turns the cache off because of a bad version, and then
/// somebody clears: the version that serves is still the bad one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clearing_after_the_cache_was_turned_off_still_warns_of_what_serves() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    built(&hub, space, "1", by(hub.user)).await.unwrap();
    let off = Hub::on(hub.host.clone(), config());
    let cleared = (off.deployer)
        .clear_cache(&hub.reload(space).await, hub.user, None)
        .await
        .unwrap();
    assert!(cleared.serving_from_cache, "{cleared:?}");
}

/// Questions that fail after the clearing do not make it a failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_cannot_be_told_after_a_clearing_is_a_warning_and_no_error() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    built(&hub, space, "1", by(hub.user)).await.unwrap();
    let kept = slot(&hub.layout, space, 0, 1, 1);
    let row = hub.reload(space).await;
    hub.on_the_database("ALTER TABLE environments RENAME TO gone")
        .await;
    let cleared = hub.deployer.clear_cache(&row, hub.user, None).await;
    let cleared = cleared.unwrap();
    assert_eq!(cleared.generation, 1);
    assert!(cleared.serving_from_cache && cleared.deploying_from_cache);
    assert!(!kept.exists());
}

/// A build that runs during a clearing is not stopped and goes live: the answer
/// says so, also when nothing served before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clearing_says_that_a_running_build_may_still_go_live() {
    let hub = Hub::with(curated("1GiB")).await;
    let sales = rust_space(&hub, "sales").await;
    let other = rust_space(&hub, "other").await;
    let python = hub.space("python").await.id;
    let answer = async |space: SpaceId| {
        let row = hub.reload(space).await;
        let cleared = hub.deployer.clear_cache(&row, hub.user, None).await;
        let cleared = cleared.unwrap();
        (cleared.serving_from_cache, cleared.deploying_from_cache)
    };
    let (begun, waits) = (
        Arc::new(tokio::sync::Semaphore::new(0)),
        Arc::new(tokio::sync::Semaphore::new(0)),
    );
    let (tell, wait) = (begun.clone(), waits.clone());
    hub.fake.prepare_with(Some(Arc::new(move |spec, _| {
        let (tell, wait) = (tell.clone(), wait.clone());
        Box::pin(async move {
            tell.add_permits(1);
            wait.acquire().await.unwrap().forget();
            Ok(EnvironmentRef {
                path: PathBuf::from("/nowhere"),
                key: spec.key,
                reused: false,
            })
        })
    })));
    assert_eq!(answer(sales).await, (false, false));
    let deploying = async {
        let project = project("python", "");
        let python = hub.begin(python, &fastapi_files(&project, "app = 1")).await;
        let (ended, ()) = tokio::join!(deploy(&hub, sales, "1", by(hub.user)), async {
            begun.acquire_many(2).await.unwrap().forget();
            assert_eq!(answer(sales).await, (false, true));
            assert_eq!(answer(other).await, (false, false));
            assert_eq!(answer(python.space_id).await, (false, false));
            waits.add_permits(2);
        });
        assert_eq!(ended.state, DeploymentState::Succeeded);
        hub.finish(python.id).await;
    };
    deploying.await;
    assert_eq!(answer(sales).await, (true, false));
}

#[test]
fn the_store_is_pruned_to_its_size_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
    assert_eq!(prune_cargo_cache(&layout, 0).unwrap(), Default::default());
    let (one, two) = (SpaceId::new(), SpaceId::new());
    let old = slot(&layout, one, 0, 1, 2);
    let young = slot(&layout, two, 0, 1, 2);
    let (long_ago, just_used) = (archive_of(&layout, 1, 2, 9), archive_of(&layout, 2, 2, 0));
    let unfinished = layout.cargo_archives().join(".new-x");
    std::fs::write(&unfinished, "half").unwrap();

    let whole = prune_cargo_cache(&layout, 20 * MIB).unwrap();
    assert_eq!((whole.slots, whole.archives, whole.freed_bytes), (0, 0, 0));
    assert!((8 * MIB..9 * MIB).contains(&whole.kept_bytes), "{whole:?}");
    // Slots go before archives, and the older one first.
    let first = prune_cargo_cache(&layout, 7 * MIB).unwrap();
    assert_eq!((first.slots, first.archives), (1, 0), "{first:?}");
    assert!(!old.exists() && young.exists());
    let second = prune_cargo_cache(&layout, 3 * MIB).unwrap();
    assert_eq!((second.slots, second.archives), (1, 1), "{second:?}");
    assert!(!young.exists() && !long_ago.exists() && just_used.exists());
    assert!(second.too_large.is_empty(), "{second:?}");

    // One that is too large by itself goes, and nothing goes in its place.
    let small = slot(&layout, one, 0, 2, 1);
    let large = slot(&layout, two, 0, 2, 6);
    let third = prune_cargo_cache(&layout, 5 * MIB).unwrap();
    assert!(!large.exists() && small.exists() && just_used.exists());
    assert_eq!(third.too_large.len(), 1);
    assert_eq!(third.too_large[0].0, two);
    assert!(unfinished.exists());
    // What a slot links to is neither counted nor removed.
    let outside = dir.path().join("outside");
    std::fs::write(&outside, vec![1; 9 * MIB as usize]).unwrap();
    std::os::unix::fs::symlink(&outside, small.join("link")).unwrap();
    std::os::unix::fs::symlink(dir.path(), small.join("dir")).unwrap();
    let none = prune_cargo_cache(&layout, 0).unwrap();
    assert!(none.freed_bytes < 5 * MIB, "{none:?}");
    assert!(!small.exists() && outside.exists());
}

/// Before a build and after it, also after one that failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_makes_room_before_and_after() {
    let hub = Hub::with(curated("4MiB")).await;
    let space = rust_space(&hub, "sales").await;
    for fails in [false, true] {
        let old = slot(&hub.layout, space, 0, 1, 5);
        let layout = hub.layout.clone();
        let (seen, kept) = (old.clone(), slot_name(0, 2));
        hub.fake.prepare_with(Some(Arc::new(move |spec, _| {
            let gone = !seen.exists();
            slot(&layout, space, 0, 2, 6);
            Box::pin(async move {
                assert!(gone, "no room was made before");
                if fails {
                    return Err(Error::new(ErrorCode::RestorePackageBuildFailed, "no."));
                }
                Ok(EnvironmentRef {
                    path: PathBuf::from("/nowhere"),
                    key: spec.key,
                    reused: false,
                })
            })
        })));
        let ended = deploy(&hub, space, &fails.to_string(), by(hub.user)).await;
        let log = log_of(&hub, &ended);
        assert!(!hub.layout.cargo_targets(space).join(&kept).exists());
        assert!(log.contains("more than `cache.max_size`"), "{log}");
    }
}

/// D25: the way out of a directory that fails every build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_build_that_took_a_directory_says_how_to_do_without() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    for took in [false, true] {
        hub.fake.prepare_with(Some(Arc::new(move |_, _| {
            let mut error = Error::new(ErrorCode::RestorePackageBuildFailed, "it failed.");
            if took {
                error = error.with_cause(KEPT_TARGET);
            }
            Box::pin(async move { Err(error) })
        })));
        let ended = deploy(&hub, space, "1", by(hub.user)).await;
        let message = hub.deployer.deployment_error(&ended).unwrap().message;
        for text in [log_of(&hub, &ended), message] {
            for says in ["--clean-build", "openseat cache clear --space sales"] {
                assert_eq!(text.contains(says), took, "{text}");
            }
        }
    }
}

/// What builds, generations and spaces that are gone left, of whichever node;
/// and nothing of what runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_clean_up_removes_leftovers_and_nothing_of_a_running_build() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    let layout = hub.layout.clone();
    let dirs = |age: u64| {
        let build = BuildId::new();
        let dirs = [layout.cargo_crates(build), layout.cargo_incoming(build)];
        for dir in &dirs {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("x"), "x").unwrap();
            aged(dir, age);
        }
        (build, dirs)
    };
    let there = |dirs: &[PathBuf; 2]| dirs.each_ref().map(|dir| dir.exists());

    // A build of some member: its claim, its note, and its directories,
    // however old they are. Nothing looks at which member it is.
    built(&hub, space, "1", by(hub.user)).await.unwrap();
    let mut row = {
        let key = content_key(hub.fake.prepared().last().unwrap());
        hub.store.environment_by_key(&key).await.unwrap().unwrap()
    };
    row.id = openseat_types::id::EnvironmentId::new();
    row.key = "a".repeat(64);
    // The clean-up is given the time of the files, not that of the clock.
    row.last_used_at = wall();
    row.state = openseat_store::model::EnvironmentState::Building;
    hub.store.insert_environment(&row).await.unwrap();
    let node = NodeId(config().node_id);
    let claimed = hub.store.claim_environment(row.id, &node, hub.now()).await;
    assert_eq!(claimed.unwrap(), EnvironmentClaimed::Yes(1));
    let note = |tree: &str, build: &str| {
        let tree = layout.environment(tree);
        std::fs::create_dir_all(tree.parent().unwrap()).unwrap();
        let name = tree.file_name().unwrap().to_str().unwrap().to_owned();
        std::fs::write(tree.with_file_name(format!(".building-{name}")), build).unwrap();
    };
    let (running, of_running) = dirs(50);
    note(&format!("{}.1", "a".repeat(64)), &running.to_string());
    // One that was cut off has a note and no claim; one has neither; and one
    // is too young to say.
    let (cut_off, of_cut_off) = dirs(50);
    note(&format!("{}.7", "b".repeat(64)), &cut_off.to_string());
    let (_, of_nobody) = dirs(50);
    let (_, young) = dirs(0);
    // An archive that was never finished, and one that is being written.
    std::fs::create_dir_all(layout.cargo_archives()).unwrap();
    let halves = [(".new-old", 30), (".new-now", 1)].map(|(name, age)| {
        let path = layout.cargo_archives().join(name);
        std::fs::write(&path, "half").unwrap();
        aged(&path, age);
        path
    });
    // Slots: of the generation before, of this one, and of a deleted space.
    hub.store.next_cargo_cache_generation(space).await.unwrap();
    let before = slot(&layout, space, 0, 1, 1);
    let this = slot(&layout, space, 1, 1, 1);
    let deleted = slot(&layout, SpaceId::new(), 0, 1, 1);
    // What a removal that stopped half-way left.
    let half_gone = layout.cargo_removing().join(BuildId::new().to_string());
    std::fs::create_dir_all(half_gone.join("x")).unwrap();

    let report = hub.deployer.run_once(wall()).await;
    assert!(report.lease_held && report.errors.is_empty(), "{report:?}");
    assert_eq!(there(&of_running), [true, true], "a build that runs");
    assert_eq!(there(&young), [true, true], "too young");
    assert_eq!(there(&of_cut_off), [false, false]);
    assert_eq!(there(&of_nobody), [false, false]);
    assert_eq!(halves.each_ref().map(|half| half.exists()), [false, true]);
    assert!(!before.exists() && this.exists());
    assert!(!deleted.parent().unwrap().exists() && !half_gone.exists());
    assert_eq!(report.cargo_cache, 4 + 1 + 1 + 1 + 1);

    // A note that cannot be read may be that of any of them.
    let (_, unsure) = dirs(50);
    note(&format!("{}.1", "a".repeat(64)), "?");
    hub.deployer.run_once(wall()).await;
    assert_eq!(there(&unsure), [true, true]);
    assert_eq!(there(&of_running), [true, true]);
    // The claim is let go: the build has ended.
    hub.store
        .release_environment_claim(row.id, 1, &node, &node, row.state, hub.now())
        .await
        .unwrap();
    hub.deployer.run_once(wall() + HOUR).await;
    assert_eq!(there(&of_running), [false, false]);
    assert_eq!(there(&young), [false, false]);

    // A cache that was turned off takes no room.
    let off = Hub::on(hub.host.clone(), config());
    assert!(this.exists());
    off.deployer.run_once(wall()).await;
    assert!(!this.exists());
}

/// A space that is deleted takes its slots with it. One that another node has
/// next, or that comes to a galaxy, keeps them: they are on the shared
/// directory, and each is still for the person it was made by.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_slots_of_a_space_that_is_deleted_moved_or_given_away() {
    let hub = Hub::with(curated("1GiB")).await;
    let space = rust_space(&hub, "sales").await;
    let first = built(&hub, space, "1", by(hub.user)).await.unwrap();
    let kept = slot(&hub.layout, space, 0, 1, 1);
    let at = std::fs::metadata(&kept).unwrap().ino();

    let other_node = {
        let mut host = hub.host.clone();
        host.backend = Scripted::new(host.fake.clone());
        let config = DeployConfig {
            node_id: "node-2".into(),
            one_member: false,
            ..curated("1GiB")
        };
        join_member_as(&hub.store.inner, "node-2", "two", false).await;
        Hub::on(host, config)
    };
    other_node.deployer.recover().await.unwrap();
    assert!(other_node.deployer.run_once(wall()).await.lease_held);
    let there = built(&other_node, space, "2", by(hub.user)).await.unwrap();
    assert_eq!(cache_of(&there), cache_of(&first));
    assert_eq!(std::fs::metadata(&kept).unwrap().ino(), at);

    let gown = hub.user("gown").await;
    let galaxy = hub.galaxy("analytics", gown).await;
    hub.move_space(space, MoveTo::Galaxy(galaxy), hub.user)
        .await
        .unwrap();
    assert!(other_node.deployer.run_once(wall()).await.lease_held);
    assert!(kept.exists());

    let stays = {
        let other = rust_space(&hub, "other").await;
        slot(&hub.layout, other, 0, 1, 1)
    };
    hub.deployer
        .delete_space(space, Some(hub.user))
        .await
        .unwrap();
    assert!(!hub.layout.cargo_targets(space).exists());
    assert!(stays.exists());
}

#[test]
fn a_slot_says_its_generation() {
    assert_eq!(slot_generation(&slot_name(0, 1)), Some(0));
    assert_eq!(slot_generation(&slot_name(300, 1)), Some(300));
    for other in ["", "..", &"g".repeat(64), &"0".repeat(63)] {
        assert_eq!(slot_generation(other), None, "{other}");
    }
}
