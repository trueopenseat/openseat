//! Spaces that a galaxy owns (GX2): they are made, run, rebuilt and tidied
//! as a personal space is, and a move to another owner gives their units
//! the new owner's variables. And spaces whose owner this release cannot
//! read: it starts nothing of such a space, changes nothing of it and
//! removes nothing that belongs to it; what waits is left for the node of
//! the newer release that wrote the owner.
//!
//! Following is tested in `follow.rs`, held archives in `foreign.rs`, mail
//! in `mail.rs`, moves of a backend in `moving.rs` and notifications in
//! `notify.rs`, beside their fakes.

mod common;

use common::*;
use openseat_deploy::approval::{self, Part};
use openseat_deploy::rebuild::OWNER_NOT_KNOWN;
use openseat_deploy::{NewOwner, TakeOver};
use openseat_dispatch::InstanceState;
use openseat_exec::fake::{Behaviour, RunBehaviour};
use openseat_store::model::{
    ChangeState, Deployment, DeploymentState, Environment, EnvironmentKind, EnvironmentState,
    MoveTo, NodeId, Owner, Principal, Run, Space, SpaceRole,
};
use openseat_store::repo::{
    AccessRepo, BackendRepo, DeploymentRepo, EnvironmentRepo, IntegrationRepo, MemberRepo, RunRepo,
    ScheduleRepo, SpaceRepo,
};
use openseat_types::api::Timestamp;
use openseat_types::api::backends::BackendState;
use openseat_types::api::rebuilds::{RebuildRequest, RebuildSpaceState, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::{BundleId, InstanceId, SpaceId, UserId, VersionId};
use openseat_types::ports::{
    ClaimReason, Claimed, Dropped, PlaceLimits, Placement, PortFuture, Restamped, RunningPlaces,
};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DAY: i64 = 86_400_000;

fn ms(text: &str) -> i64 {
    text.parse::<Timestamp>().unwrap().as_millis()
}

/// A deployed service with one instance.
async fn service(hub: &Hub, name: &str) -> Space {
    let space = hub.space(name).await;
    hub.deploy(space.id, &fastapi_files(&project(name, ""), MAIN_PY))
        .await;
    hub.reload(space.id).await
}

fn job_project(name: &str, content_type: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"{content_type}\"\n\n{more}")
}

/// A deployed job. The runner is not started.
async fn job(hub: &Hub, name: &str, more: &str) -> Space {
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = job_project(name, "script-bash", more);
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.reload(space.id).await
}

/// A deployed document, whose runs publish outputs.
async fn document(hub: &Hub, name: &str) -> Space {
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = job_project(name, "quarto", "");
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("report.qmd", "# One\n")],
    )
    .await;
    hub.reload(space.id).await
}

/// The next Hub process on the same host, with its runner.
fn next_node(hub: &Hub) -> Hub {
    let next = Hub::on(hub.host.clone(), config());
    next.deployer.start_runner();
    next
}

/// Lets the Hub work for a while: enough for a start that is on its way.
async fn work(hub: &Hub) {
    for _ in 0..40 {
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
    }
}

fn assert_elsewhere<T: std::fmt::Debug>(way: &str, answer: Result<T>) {
    let error: Error = answer.expect_err(way);
    assert_eq!(
        error.code,
        ErrorCode::NodeSpaceElsewhere,
        "{way}: {error:?}"
    );
}

/// What the backend was asked to start: instances, and runs.
fn started(hub: &Hub) -> (usize, usize) {
    (hub.starts(), hub.fake.run_specs().len())
}

/// A `Placement` that gives every place and notes the space of each claim.
#[derive(Default)]
struct Places {
    claimed: Mutex<Vec<SpaceId>>,
}

impl Placement for Places {
    fn claim<'a>(
        &'a self,
        space: SpaceId,
        _version: VersionId,
        _wanted: i64,
        _limits: PlaceLimits,
        _reason: ClaimReason,
        _user: Option<UserId>,
    ) -> PortFuture<'a, Result<Claimed>> {
        self.claimed.lock().unwrap().push(space);
        Box::pin(async { Ok(Claimed::Yes) })
    }

    fn give_back<'a>(
        &'a self,
        _space: SpaceId,
        _version: VersionId,
        _wanted: i64,
        _user: Option<UserId>,
    ) -> PortFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shrink<'a>(
        &'a self,
        _space: SpaceId,
        _version: VersionId,
        _wanted: i64,
        _min: u32,
        _user: Option<UserId>,
    ) -> PortFuture<'a, Result<bool>> {
        Box::pin(async { Ok(true) })
    }

    fn restamp<'a>(
        &'a self,
        _space: SpaceId,
        _version: VersionId,
        _from: i64,
        _to: i64,
        _max: u32,
    ) -> PortFuture<'a, Result<Restamped>> {
        Box::pin(async { Ok(Restamped::Moved { left: 0 }) })
    }

    fn declare<'a>(&'a self, _: SpaceId, _: i64, _: u32) -> PortFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn compare<'a>(
        &'a self,
        _: &'a [RunningPlaces],
        _: &'a openseat_types::ports::Unseen,
    ) -> PortFuture<'a, Result<Vec<Dropped>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// The two variables of a galaxy's space.
fn galaxy_variables(env: &std::collections::BTreeMap<String, String>) -> [Option<&str>; 2] {
    ["OPENSEAT_GALAXY", "OPENSEAT_GALAXY_ID"].map(|name| env.get(name).map(String::as_str))
}

/// The one ready instance of the space, if it has just one.
fn ready(hub: &Hub, space: SpaceId) -> Option<InstanceId> {
    match hub.instances(space, InstanceState::Ready).as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// `sales` runs while it goes into a galaxy and out again to another
/// account: each time a new instance takes over with the variables of the
/// new owner, no request is lost, and the schedule of a job that moves the
/// same way goes on firing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_replaces_the_units() {
    let hub = Hub::new().await;
    hub.clock.move_wall(ms("2026-12-01T06:50:00Z") - hub.now());
    let gown = hub.user("gown").await;
    let plain = hub.user("pub-plain").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let sales = service(&hub, "sales").await;
    let other = job(&hub, "other", "[job]\nschedule = \"0 7 * * *\"\n").await;
    hub.deployer.start_runner();
    let id = analytics.to_string();
    let named = [Some("analytics"), Some(id.as_str())];
    let ways = [
        (MoveTo::Galaxy(analytics), hub.user, named),
        (MoveTo::Offered(plain), plain, [None, None]),
    ];
    let mut runs = 0;
    for (to, by, variables) in ways {
        // After a night without a request it has none.
        hub.served_by(sales.id).await;
        let old = ready(&hub, sales.id).unwrap();
        if to == MoveTo::Offered(plain) {
            for space in [&sales, &other] {
                hub.offer(space.id, plain, gown).await;
            }
        }
        let was = hub.reload(sales.id).await.owner;
        let moved = AtomicBool::new(false);
        let requests = async {
            let mut answered = 0;
            while !moved.load(Ordering::SeqCst) {
                hub.served_by(sales.id).await;
                answered += 1;
                hub.breathe().await;
            }
            answered
        };
        let moving = async {
            let after = hub.move_space(sales.id, to, by).await.unwrap();
            assert_eq!(after, hub.reload(sales.id).await);
            hub.until("the new instance to take over", || async {
                ready(&hub, sales.id).is_some_and(|now| now != old) && hub.stops().contains(&old)
            })
            .await;
            moved.store(true, Ordering::SeqCst);
            after
        };
        let (answered, after) = tokio::join!(requests, moving);
        assert!(answered > 0);
        let now = ready(&hub, sales.id).unwrap();
        assert_eq!(
            galaxy_variables(&hub.spec_of(&now).env),
            variables,
            "{to:?}"
        );
        hub.served_by(sales.id).await;
        assert_eq!(after.active_version_id, sales.active_version_id);
        assert!(
            hub.store
                .list_unfinished_deployments()
                .await
                .unwrap()
                .is_empty()
        );

        // The event names both owners.
        let said = hub.events.last("space.owner_changed").unwrap();
        assert_eq!((said.space_id, said.actor_id), (Some(sales.id), Some(by)));
        let of = |owner: Owner| match owner {
            Owner::User(id) => serde_json::json!({ "kind": "user", "id": id.to_string() }),
            _ => serde_json::json!({ "kind": "galaxy", "id": id, "name": "analytics" }),
        };
        assert_eq!(
            said.detail,
            serde_json::json!({ "from": of(was), "to": of(after.owner) })
        );

        // The schedule fires after the move, and the run has the variables.
        hub.move_space(other.id, to, by).await.unwrap();
        // To half a minute after the next 07:00.
        let seven = 7 * 3_600_000 + 30_000;
        let left = DAY - (hub.now() - seven).rem_euclid(DAY);
        hub.clock
            .advance(Duration::from_millis(u64::try_from(left).unwrap()));
        let tick = hub.deployer.tick_schedules().await.unwrap();
        assert_eq!(tick.started.len(), 1, "{tick:?}");
        runs += 1;
        let run = hub.run_ended(tick.started[0]).await;
        assert_eq!(run.state, RunState::Succeeded, "{run:?}");
        assert_eq!(run.requested_by, None);
        let specs = hub.fake.run_specs();
        assert_eq!(specs.len(), runs);
        assert_eq!(galaxy_variables(&specs[runs - 1].env), variables, "{to:?}");
    }
}

/// What a personal space's instance and run are given is what they were
/// given before there were galaxies. The hashes are pinned beside the
/// builder of the specs (`the_spec_hash_of_each_older_kind_is_pinned`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_personal_space_has_no_new_variable() {
    let hub = Hub::new().await;
    let sales = service(&hub, "sales").await;
    let hash = hub.dispatcher.status(sales.id).unwrap().spec_hash;
    let instance = ready(&hub, sales.id).unwrap();
    let given = |env: &std::collections::BTreeMap<String, String>| -> Vec<String> {
        env.keys()
            .filter(|name| name.starts_with("OPENSEAT_"))
            .cloned()
            .collect()
    };
    let shared = [
        "OPENSEAT_BASE_PATH",
        "OPENSEAT_CONTENT_TYPE",
        "OPENSEAT_DATA_DIR",
    ];
    assert_eq!(
        given(&hub.spec_of(&instance).env),
        [
            &shared[..],
            &[
                "OPENSEAT_INSTANCE",
                "OPENSEAT_SOCKET",
                "OPENSEAT_SPACE",
                "OPENSEAT_SPACE_ID",
                "OPENSEAT_URL",
                "OPENSEAT_VERSION",
            ],
        ]
        .concat()
    );
    let other = job(&hub, "other", "").await;
    hub.deployer.start_runner();
    let run = hub
        .deployer
        .request_run(other.id, Some(hub.user))
        .await
        .unwrap();
    hub.run_ended(run.id).await;
    assert_eq!(
        given(&hub.fake.run_specs()[0].env),
        [
            &shared[..],
            &[
                "OPENSEAT_RUN",
                "OPENSEAT_SPACE",
                "OPENSEAT_SPACE_ID",
                "OPENSEAT_URL",
                "OPENSEAT_VARIANT",
                "OPENSEAT_VERSION",
            ],
        ]
        .concat()
    );
    // In and out again, to the same account: the same hash as before.
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let wanted = async || {
        let spec = hub.deployer.wanted_spec(sales.id).await.unwrap().unwrap();
        Some(spec.spec_hash)
    };
    assert_eq!(wanted().await, hash);
    hub.move_space(sales.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    assert_ne!(wanted().await, hash);
    hub.offer(sales.id, hub.user, gown).await;
    hub.move_space(sales.id, MoveTo::Offered(hub.user), hub.user)
        .await
        .unwrap();
    assert_eq!(wanted().await, hash);
}

/// A move of a space is refused while a deployment, a change or a move of
/// its backend is under way, and changes nothing. Once that is over the
/// space moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_waits_for_nothing_that_runs() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.fake.share_moving_with(&b.fake);
    let admin = hub.administrator("adm").await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let sales = service(&hub, "sales").await;
    let into = MoveTo::Galaxy(analytics);
    let refused = async |what: &str| {
        let before = hub.reload(sales.id).await;
        let seen = (hub.starts(), hub.stops(), hub.events.kinds("space.").len());
        let refusal = hub.move_space(sales.id, into, hub.user).await.unwrap_err();
        assert_eq!(refusal.code, ErrorCode::DeployInProgress, "{what}");
        assert!(refusal.message.contains("a change"), "{}", refusal.message);
        assert_eq!(hub.reload(sales.id).await, before, "{what}");
        let now = (hub.starts(), hub.stops(), hub.events.kinds("space.").len());
        assert_eq!(now, seen, "{what}");
    };

    hub.backend.hold_prepare(true);
    let changed = format!("{UV_LOCK}\n# another\n");
    let project = project("sales", "");
    let files = [
        ("openseat.toml", project.as_str()),
        ("main.py", MAIN_PY),
        ("uv.lock", changed.as_str()),
    ];
    let begun = hub.begin(sales.id, &files).await;
    refused("a deployment").await;
    hub.backend.hold_prepare(false);
    assert_eq!(hub.finish(begun.id).await.state, DeploymentState::Succeeded);

    hub.store.hold("update_change", 1);
    let change = hub.deployer.restart(sales.id, hub.user).await.unwrap();
    refused("a change").await;
    hub.store.let_go("update_change");
    hub.succeeded(&change).await;

    hub.fake.write_space_file(sales.id, "notes.txt", "kept");
    b.fake.pause_move_operation("take_space", sales.id, true);
    let request = RebuildRequest {
        spaces: vec![sales.name.clone()],
        to_backend: Some("b".into()),
        ..RebuildRequest::default()
    };
    let rebuild = hub
        .deployer
        .start_rebuild(admin, request, &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the backend's move to wait", || async {
        b.fake.waits_in("take_space", sales.id)
    })
    .await;
    refused("a move of the backend").await;
    b.fake.pause_move_operation("take_space", sales.id, false);
    assert_eq!(
        rebuilt(&hub, rebuild.id).await,
        RebuildSpaceState::Succeeded
    );

    let moved = hub.move_space(sales.id, into, hub.user).await.unwrap();
    assert_eq!(moved.owner, Owner::Galaxy(analytics));
    assert_eq!(moved.backend.as_deref(), Some("b"));
}

/// How the one space of a rebuild ended.
async fn rebuilt(hub: &Hub, id: openseat_types::id::RebuildId) -> RebuildSpaceState {
    let read = async || hub.deployer.rebuild(id).await.unwrap().unwrap();
    hub.until("the rebuild to end", || async {
        read().await.state != RebuildState::Running
    })
    .await;
    read().await.spaces[0].state
}

/// A rebuild and a move of the backend of a galaxy's space ask whether the
/// administrator who started them is among the backend's `publishers`: the
/// galaxy has no account of its own. Of a personal space they ask for its
/// owner, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_of_a_galaxys_space_goes_by_its_administrator() {
    let mut config = config();
    for backend in ["a", "b"] {
        config
            .publishers
            .insert(backend.into(), vec!["team".into()]);
    }
    let (hub, b) = Hub::with_backends_a_and_b_and(config).await;
    hub.fake.share_moving_with(&b.fake);
    let listed = hub.administrator("adm").await;
    let unlisted = hub.administrator("adm2").await;
    hub.group("team", &[listed, hub.user]).await;
    let analytics = hub.galaxy("analytics", unlisted).await;
    service(&hub, "ingest").await;
    let ingest = hub.store.space_by_name("ingest").await.unwrap().unwrap();
    hub.move_space(ingest.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    let start = async |space: &str, by: UserId, to: Option<&str>| {
        let request = RebuildRequest {
            spaces: vec![space.parse().unwrap()],
            to_backend: to.map(str::to_owned),
            ..RebuildRequest::default()
        };
        hub.deployer
            .start_rebuild(by, request, &|_| true, &|_| true, &|_| true)
            .await
    };
    let id = start("ingest", unlisted, None).await.unwrap().id;
    assert_eq!(rebuilt(&hub, id).await, RebuildSpaceState::Failed);
    let made = hub
        .store
        .list_deployments(ingest.id, None, 1)
        .await
        .unwrap();
    assert_eq!(made[0].error_code, Some(ErrorCode::BackendNotAllowed));
    assert_eq!(made[0].user_id, unlisted);
    let refused = start("ingest", unlisted, Some("b")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendNotAllowed);
    assert_eq!(hub.reload(ingest.id).await.backend.as_deref(), Some("a"));

    let version = hub.reload(ingest.id).await.active_version_id;
    let id = start("ingest", listed, None).await.unwrap().id;
    assert_eq!(rebuilt(&hub, id).await, RebuildSpaceState::Succeeded);
    let now = hub.reload(ingest.id).await;
    assert_ne!(now.active_version_id, version);
    let id = start("ingest", listed, Some("b")).await.unwrap().id;
    assert_eq!(rebuilt(&hub, id).await, RebuildSpaceState::Succeeded);
    assert_eq!(hub.reload(ingest.id).await.backend.as_deref(), Some("b"));
    // Nothing of it was approved by anyone.
    let approved = hub.store.space_hub(ingest.id).await.unwrap().approved;
    assert_eq!(approved, Default::default());

    // The owner of `sales` is in the group; the administrator is not asked.
    service(&hub, "sales").await;
    for to in [None, Some("b")] {
        let id = start("sales", unlisted, to).await.unwrap().id;
        assert_eq!(rebuilt(&hub, id).await, RebuildSpaceState::Succeeded);
    }
}

/// A space made in a galaxy belongs to it from the start: who made it has a
/// bound rule, its first deployment starts it, and nobody approves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_is_made_in_a_galaxy() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let make = async |name: &str, galaxy| {
        let owner = NewOwner::Galaxy {
            galaxy,
            creator: hub.user,
        };
        hub.deployer
            .ensure_space_with(&name.parse().unwrap(), "fastapi", None, None, owner, None)
            .await
    };
    let (ingest, made) = make("ingest", analytics).await.unwrap();
    assert!(made);
    assert_eq!(ingest.owner, Owner::Galaxy(analytics));
    let said = hub.events.last("space.created").unwrap();
    assert_eq!(
        (said.space_id, said.actor_id),
        (Some(ingest.id), Some(hub.user))
    );
    assert_eq!(said.detail["galaxy_id"], analytics.to_string());
    let personal = service(&hub, "sales").await;
    let said = hub.events.last("space.created").unwrap();
    assert_eq!(said.space_id, Some(personal.id));
    assert!(said.detail.get("galaxy_id").is_none(), "{}", said.detail);
    let rules = hub.store.list_access_rules(ingest.id).await.unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].principal, Principal::User(hub.user));
    assert_eq!(
        (rules[0].role, rules[0].galaxy_bound),
        (SpaceRole::Collaborator, true)
    );
    let again = make("ingest", analytics).await.unwrap();
    assert_eq!(again, (ingest.clone(), false));
    let nowhere = make("board", openseat_types::id::GalaxyId::new()).await;
    assert_eq!(nowhere.unwrap_err().code, ErrorCode::RequestNotFound);
    assert!(hub.store.space_by_name("board").await.unwrap().is_none());

    hub.deploy(ingest.id, &fastapi_files(&project("ingest", ""), MAIN_PY))
        .await;
    let version = hub.active_version(ingest.id).await;
    hub.assert_serving(ingest.id, &version).await;
    let instance = ready(&hub, ingest.id).unwrap();
    let env = hub.spec_of(&instance).env;
    assert_eq!(galaxy_variables(&env)[0], Some("analytics"));
    let approved = hub.store.space_hub(ingest.id).await.unwrap().approved;
    assert_eq!(approved, Default::default());
}

/// A space comes to a galaxy while a deployment of it is built, as an
/// upload stored before is deployed after: neither is held up, and what
/// starts has the variables of the galaxy. The store refuses such a move;
/// one that got in between, or that another release made, breaks nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_goes_on_when_its_space_comes_to_a_galaxy_meanwhile() {
    let hub = Hub::new().await;
    let ingest = service(&hub, "ingest").await;
    let analytics = hub.newer_galaxy("analytics").await;
    let uploaded = hub
        .upload(
            ingest.id,
            &fastapi_files(&project("ingest", ""), "# three\n"),
        )
        .await;
    hub.backend.hold_prepare(true);
    let changed = format!("{UV_LOCK}\n# another\n");
    let project = project("ingest", "");
    let files = [
        ("openseat.toml", project.as_str()),
        ("main.py", "# two\n"),
        ("uv.lock", changed.as_str()),
    ];
    let before = hub.backend.prepares_begun();
    let begun = hub.begin(ingest.id, &files).await;
    hub.until("the build", || async {
        hub.backend.prepares_begun() > before
    })
    .await;
    hub.give(ingest.id, analytics).await;
    hub.backend.hold_prepare(false);
    let mut deployment = begun;
    for next in [Some(uploaded), None] {
        let ended = hub.finish(deployment.id).await;
        assert_eq!(ended.state, DeploymentState::Succeeded, "{ended:?}");
        let version = hub.active_version(ingest.id).await;
        assert_eq!(ended.version_id, Some(version.id));
        hub.assert_serving(ingest.id, &version).await;
        hub.until("one instance", || async {
            ready(&hub, ingest.id).is_some()
        })
        .await;
        let env = hub.spec_of(&ready(&hub, ingest.id).unwrap()).env;
        assert_eq!(galaxy_variables(&env)[0], Some("analytics"));
        let Some(bundle) = next else { break };
        deployment = hub
            .deployer
            .create_deployment(ingest.id, bundle, hub.user, false)
            .await
            .unwrap();
    }
}

/// What a deployment that is refused once it has the space's lock leaves: a
/// row that ended with `code`, with its one event, and nothing else.
async fn ended_before_it_began(hub: &Hub, space: &Space, code: ErrorCode) {
    let rows = hub.store.list_unfinished_deployments().await.unwrap();
    assert!(rows.is_empty(), "{rows:?}");
    let rows = hub
        .store
        .list_deployments(space.id, None, 100)
        .await
        .unwrap();
    let last = rows.iter().max_by_key(|row| row.id).unwrap();
    assert_eq!(last.state, DeploymentState::Failed);
    assert_eq!(last.error_code, Some(code));
    assert!(last.finished_at.is_some());
    let id = last.id.to_string();
    let of_it = |kind: &str| {
        let events = hub.events.all();
        let of_it = |e: &&Event| e.kind == kind && e.detail["deployment"] == id;
        events.iter().filter(of_it).count()
    };
    assert_eq!(of_it("deployment.failed"), 1);
    assert_eq!(of_it("deployment.queued"), 0);
    let log = hub.deployer.logs().path(last.id);
    assert!(!log.exists(), "{log:?}");
}

/// A deployment is allowed under one owner; a fetch from Git or a wait may
/// come before its row, and until the row is stored nothing refuses a move.
/// The space moves in between, in either direction: nothing of it runs as
/// the new owner's, and the new owner deploys on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_allowed_under_the_former_owner_ends_before_it_begins() {
    for (out, passed) in [(false, true), (true, true), (true, false)] {
        let hub = Hub::new().await;
        let gown = hub.user("gown").await;
        let analytics = hub.galaxy("analytics", gown).await;
        let sales = service(&hub, "sales").await;
        let (mut to, mut by) = (MoveTo::Galaxy(analytics), hub.user);
        if out {
            hub.move_space(sales.id, to, by).await.unwrap();
            hub.offer(sales.id, hub.user, gown).await;
            (to, by) = (MoveTo::Offered(hub.user), gown);
        }
        let read = hub.reload(sales.id).await;
        let project = project("sales", "");
        let files = fastapi_files(&project, "# two\n");
        let bundle = hub.upload(sales.id, &files).await;
        let asked = openseat_deploy::Asked {
            owner: passed.then_some(read.owner),
            ..openseat_deploy::Asked::by_the_hub()
        };
        hub.store.hold("lock_space", 1);
        let deployer = hub.deployer.clone();
        let deploying = tokio::spawn(async move {
            deployer
                .create_deployment_from(sales.id, bundle, by, true, None, asked)
                .await
        });
        hub.until("the lock to be asked for", || async {
            hub.store.held("lock_space") == 1
        })
        .await;
        let moved = hub.move_space(sales.id, to, hub.user).await.unwrap();
        hub.store.let_go("lock_space");
        let refused = deploying.await.unwrap().expect_err("deployed");
        assert_eq!(refused.code, ErrorCode::ConflictRevision, "{refused:?}");
        ended_before_it_began(&hub, &sales, ErrorCode::ConflictRevision).await;
        let now = hub.reload(sales.id).await;
        assert_eq!(now.active_version_id, moved.active_version_id);
        assert_eq!(now.owner, moved.owner);

        // One that comes after the move is refused before it has a row.
        if passed {
            let rows = hub
                .store
                .list_deployments(sales.id, None, 100)
                .await
                .unwrap();
            let refused = hub
                .deployer
                .create_deployment_from(sales.id, bundle, by, false, None, asked)
                .await
                .expect_err("deployed");
            assert_eq!(refused.code, ErrorCode::ConflictRevision);
            let after = hub
                .store
                .list_deployments(sales.id, None, 100)
                .await
                .unwrap();
            assert_eq!(after, rows);
            let refused = hub
                .deployer
                .activate_version(sales.id, by, 1, false, asked)
                .await
                .expect_err("rolled back");
            assert_eq!(refused.code, ErrorCode::ConflictRevision);
        }
        // The space's lock was given back.
        let begun = hub.begin(sales.id, &files).await;
        let done = hub.finish(begun.id).await;
        assert_eq!(done.state, DeploymentState::Succeeded);
    }
}

/// What the check of who may still deploy answers, set by a test.
struct Says(Mutex<Option<bool>>);

impl openseat_deploy::MayDeploy for Says {
    fn may_still_deploy(
        &self,
        _: UserId,
        _: SpaceId,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<bool>> + Send + '_>> {
        let answer = *self.0.lock().unwrap();
        Box::pin(async move { answer })
    }
}

/// The rule or the role that let the account deploy goes while its
/// deployment waits for another one: it ends before it begins. So does one
/// for which nobody can say.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_whose_account_lost_the_right_while_it_waited_ends() {
    let mut host = Hub::host(openseat_content::Registry::builtin().unwrap()).await;
    let says = Arc::new(Says(Mutex::new(Some(true))));
    host.deploy_check = says.clone();
    let hub = Hub::on(host, config());
    let sales = service(&hub, "sales").await;
    for (answer, code) in [
        (Some(false), ErrorCode::AuthForbidden),
        (None, ErrorCode::AuthForbidden),
    ] {
        *says.0.lock().unwrap() = Some(true);
        let project = project("sales", "");
        let first = hub.begin(sales.id, &fastapi_files(&project, "# a\n")).await;
        let bundle = hub
            .upload(sales.id, &fastapi_files(&project, "# b\n"))
            .await;
        *says.0.lock().unwrap() = answer;
        let (deployer, user) = (hub.deployer.clone(), hub.user);
        let waiting = tokio::spawn(async move {
            deployer
                .create_deployment(sales.id, bundle, user, true)
                .await
        });
        hub.finish(first.id).await;
        let served = hub.reload(sales.id).await.active_version_id;
        hub.until("the one that waits", || async {
            hub.clock.advance(Duration::from_millis(500));
            waiting.is_finished()
        })
        .await;
        let refused = waiting.await.unwrap().expect_err("deployed");
        assert_eq!(refused.code, code, "{refused:?}");
        ended_before_it_began(&hub, &sales, code).await;
        assert_eq!(hub.reload(sales.id).await.active_version_id, served);
    }
}

/// The notification of a space that moves is suspended, and the event says
/// from whom to whom.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_says_that_the_notification_is_suspended() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let sales = hub.space("sales").await;
    let other = hub.space("other").await;
    hub.notify_always(sales.id).await;
    for space in [other.id, sales.id] {
        hub.move_space(space, MoveTo::Galaxy(analytics), hub.user)
            .await
            .unwrap();
    }
    assert_eq!(hub.events.kinds("notify.suspended").len(), 1);
    let said = hub.events.last("notify.suspended").unwrap();
    assert_eq!(said.space_id, Some(sales.id));
    assert_eq!(
        said.detail,
        serde_json::json!({
            "reason": "owner_changed",
            "from": { "kind": "user", "id": hub.user.to_string() },
            "to": { "kind": "galaxy", "id": analytics.to_string(), "name": "analytics" },
        })
    );
}

/// Lets ten minutes of the clock and more pass, in steps, while the space
/// is asked for, so that its instance does not end for want of requests.
async fn ten_minutes_of_requests(hub: &Hub, space: SpaceId) {
    for second in 0..700 {
        hub.clock.advance(Duration::from_secs(1));
        hub.breathe().await;
        if second % 10 == 0 {
            hub.served_by(space).await;
        }
    }
}

/// Waits, while time passes, until the one ready instance of the space is
/// another than `old`, and returns its variables that name the galaxy.
async fn taken_over(hub: &Hub, space: SpaceId, old: &InstanceId) -> Option<String> {
    hub.until("a new instance to take over", || async {
        hub.clock.advance(Duration::from_millis(500));
        ready(hub, space).is_some_and(|now| now != *old)
    })
    .await;
    let env = hub.spec_of(&ready(hub, space).unwrap()).env;
    galaxy_variables(&env)[0].map(str::to_owned)
}

/// The first new instance after a move does not become ready: the old one
/// serves on, and another is tried after a while.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn units_that_were_not_replaced_after_a_move_are_tried_again() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let sales = service(&hub, "sales").await;
    let old = ready(&hub, sales.id).unwrap();
    hub.fake.push_behaviour(Behaviour::NeverReady);
    hub.move_space(sales.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    hub.until("the candidate", || async {
        !hub.instances(sales.id, InstanceState::Starting).is_empty()
    })
    .await;
    hub.served_by(sales.id).await;
    let named = taken_over(&hub, sales.id, &old).await;
    assert_eq!(named.as_deref(), Some("analytics"));
    assert_eq!(hub.events.kinds("space.units_"), Vec::<String>::new());
}

/// No new instance becomes ready after a move: an event that stays says so,
/// once, the old instance serves, and the tries go on. When one succeeds,
/// that is said too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn units_that_cannot_be_replaced_after_a_move_are_said_and_tried_on() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let sales = service(&hub, "sales").await;
    let old = ready(&hub, sales.id).unwrap();
    hub.fake.set_behaviour(Behaviour::ExitsAtStart { code: 2 });
    let starts = hub.starts();
    hub.move_space(sales.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    hub.until("the event", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.events.last("space.units_not_replaced").is_some()
    })
    .await;
    let said = hub.events.last("space.units_not_replaced").unwrap();
    assert_eq!(said.space_id, Some(sales.id));
    assert_eq!(said.reason, Some(ErrorCode::SettingsNewSpecNotReady));
    assert_eq!(said.detail["owner"]["name"], "analytics", "{}", said.detail);
    let tried = hub.starts();
    assert!(tried > starts + 1, "{tried} starts");
    // It is tried on, and said once.
    ten_minutes_of_requests(&hub, sales.id).await;
    assert!(hub.starts() > tried);
    assert_eq!(hub.events.kinds("space.units_").len(), 1);
    assert_eq!(ready(&hub, sales.id).as_ref(), Some(&old));
    hub.served_by(sales.id).await;

    hub.fake.set_behaviour(Behaviour::ReadyAfterProbes(0));
    let named = taken_over(&hub, sales.id, &old).await;
    assert_eq!(named.as_deref(), Some("analytics"));
    hub.until("the end to be said", || async {
        hub.events.kinds("space.units_").len() == 2
    })
    .await;
    assert!(hub.events.last("space.units_replaced").is_some());
}

/// The answer of a move's commit is lost: the space is read again, and the
/// move goes on as one that was answered. Its events were written with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_whose_answer_is_lost_goes_on() {
    use openseat_store::repo::EventRepo;
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let sales = service(&hub, "sales").await;
    hub.notify_always(sales.id).await;
    let old = ready(&hub, sales.id).unwrap();
    hub.store.arm("move_space", 1);
    let moved = hub
        .move_space(sales.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    assert_eq!(hub.store.fired("move_space"), 1);
    assert_eq!(moved, hub.reload(sales.id).await);
    assert_eq!(moved.owner, Owner::Galaxy(analytics));
    let stored = hub
        .store
        .list_events(Some(sales.id), None, 100)
        .await
        .unwrap();
    for kind in ["space.owner_changed", "notify.suspended"] {
        let of_kind = stored.iter().filter(|event| event.kind == kind);
        assert_eq!(of_kind.count(), 1, "{kind}");
    }
    assert_eq!(hub.events.kinds("space.owner_changed").len(), 1);
    let named = taken_over(&hub, sales.id, &old).await;
    assert_eq!(named.as_deref(), Some("analytics"));
}

/// A run whose space moves after the runner took it up, and before its unit
/// is made, has the variables of the new owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_taken_up_before_a_move_starts_with_the_new_owners_variables() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let board = job(&hub, "board", "").await;
    let run = hub.deployer.request_run(board.id, Some(hub.user)).await;
    // The look whether it was cancelled, after its space was read.
    hub.store.hold("run", 1);
    hub.deployer.start_runner();
    hub.until("the run to be taken up", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.store.held("run") == 1
    })
    .await;
    hub.move_space(board.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    hub.store.let_go("run");
    let ended = hub.run_ended(run.unwrap().id).await;
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let specs = hub.fake.run_specs();
    assert_eq!(galaxy_variables(&specs[0].env)[0], Some("analytics"));
}

/// While a move's new instance starts, the space is free for a change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_does_not_wait_for_the_units_of_a_move() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let sales = service(&hub, "sales").await;
    hub.fake.push_behaviour(Behaviour::NeverReady);
    hub.move_space(sales.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    hub.until("the candidate", || async {
        !hub.instances(sales.id, InstanceState::Starting).is_empty()
    })
    .await;
    let mut settings = hub.reload(sales.id).await.settings;
    settings.capacity.max_instances = Some(3);
    let changing = hub
        .deployer
        .change_settings(sales.id, hub.user, settings.clone(), None, false);
    // The clock stands still, so the candidate cannot end meanwhile.
    tokio::time::timeout(Duration::from_secs(10), changing)
        .await
        .expect("the change waits for the candidate")
        .unwrap();
    assert_eq!(hub.reload(sales.id).await.settings, settings);
}

/// A change that is under way for so long that the space could move leaves
/// what it was asked for under the former owner undone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_ends_when_its_space_moves_while_it_rolls_out() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    for what in ["settings", "secret", "address", "rollback"] {
        let ingest = service(&hub, &format!("in-{what}")).await;
        let (by, id) = (hub.user, ingest.id);
        if what == "address" {
            let alias = "shop".parse().unwrap();
            hub.deployer.add_alias(id, by, &alias).await.unwrap();
        }
        if what == "rollback" {
            let project = project("in-rollback", "");
            hub.deploy(id, &fastapi_files(&project, "# two\n")).await;
        }
        let (before, old) = (hub.reload(id).await, ready(&hub, id).unwrap());
        // The candidate becomes ready only after some time of the clock.
        hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
        let change = match what {
            "settings" => {
                let mut settings = before.settings.clone();
                settings.launch.env = [("LEVEL".to_owned(), "1".to_owned())].into();
                let asked = hub
                    .deployer
                    .change_settings(id, by, settings, None, false)
                    .await;
                let openseat_deploy::SettingsOutcome::Change(change) = asked.unwrap() else {
                    panic!("a launch setting is a change to follow");
                };
                change
            }
            "secret" => {
                let set = hub.deployer.set_secret(id, by, "KEY", "value", false);
                set.await.unwrap()
            }
            "address" => {
                let set = hub.deployer.set_primary_address(id, by, "shop");
                set.await.unwrap()
            }
            _ => {
                let asked = openseat_deploy::Asked::by_the_hub();
                let set = hub.deployer.activate_version(id, by, 1, false, asked);
                set.await.unwrap()
            }
        };
        hub.until("the candidate", || async {
            !hub.instances(id, InstanceState::Starting).is_empty()
        })
        .await;
        // The store lets a space with such an old change go.
        hub.clock.move_wall(2 * 3_600_000);
        let moved = hub
            .move_space(id, MoveTo::Galaxy(analytics), by)
            .await
            .unwrap();
        hub.until("the change to end", || async {
            hub.clock.advance(Duration::from_millis(500));
            let row = hub.store.change(change.id).await.unwrap().unwrap();
            row.state.is_terminal()
        })
        .await;
        let ended = hub.deployer.wait_change(change.id).await.unwrap();
        assert_eq!(
            (ended.state, ended.error_code),
            (ChangeState::Failed, Some(ErrorCode::ConflictRevision)),
            "{what}"
        );
        assert_eq!(hub.reload(id).await, moved, "{what}");
        assert!(hub.store.list_secrets(id).await.unwrap().is_empty());
        let url = hub.deployer.primary_url(&moved).await.unwrap();
        assert!(!url.contains("shop"), "{url}");
        // What runs is what is stored, with the variables of the galaxy.
        hub.until("the galaxy's variables", || async {
            hub.clock.advance(Duration::from_millis(500));
            ready(&hub, id).is_some_and(|now| {
                let env = hub.spec_of(&now).env;
                now != old
                    && galaxy_variables(&env)[0] == Some("analytics")
                    && !env.contains_key("LEVEL")
            })
        })
        .await;
    }
}

/// So does a rollback of a job, which has no instances to replace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_of_a_job_ends_when_its_space_moves_before_it_is_stored() {
    const WRITE: &str = "activate_job_version_with";
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let board = job(&hub, "board", "").await;
    let project = job_project("board", "script-bash", "");
    let files = [("openseat.toml", project.as_str()), ("main.sh", "echo 2\n")];
    hub.deploy(board.id, &files).await;
    hub.store.hold(WRITE, 1);
    let change = hub
        .deployer
        .activate_version(
            board.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.until("the write", || async { hub.store.held(WRITE) == 1 })
        .await;
    hub.clock.move_wall(2 * 3_600_000);
    let moved = hub
        .move_space(board.id, MoveTo::Galaxy(analytics), hub.user)
        .await
        .unwrap();
    hub.store.let_go(WRITE);
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.error_code, Some(ErrorCode::ConflictRevision));
    assert_eq!(hub.reload(board.id).await, moved);
}

/// A deletion by who could delete the space as it was read, and not as it
/// is now, is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_of_a_space_read_before_its_move_is_refused() {
    let hub = Hub::new().await;
    let gown = hub.user("gown").await;
    let analytics = hub.galaxy("analytics", gown).await;
    let read = service(&hub, "sales").await;
    let into = MoveTo::Galaxy(analytics);
    let moved = hub.move_space(read.id, into, hub.user).await.unwrap();
    let deleting = hub.deployer.delete_space_as_read(read, Some(hub.user));
    let refused = deleting.await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::ConflictRevision);
    let deleting = hub.deployer.delete_space_as_read(moved, Some(gown));
    deleting.await.unwrap();
}

/// A deletion that the former owner began deletes nothing of a space that
/// has moved meanwhile, into a galaxy or out of one: nothing of it ends
/// when the move comes before the deletion's last read, and the space and
/// its data stay when it comes before the deletion's write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_begun_under_the_former_owner_deletes_nothing() {
    for (out, held) in [
        (false, "remains_of"),
        (true, "remains_of"),
        (false, "delete_space_leaving"),
        (true, "delete_space_leaving"),
    ] {
        let hub = Hub::new().await;
        let gown = hub.user("gown").await;
        let analytics = hub.galaxy("analytics", gown).await;
        let board = job(&hub, "board", "").await;
        let mut to = (MoveTo::Galaxy(analytics), hub.user);
        if out {
            hub.move_space(board.id, to.0, to.1).await.unwrap();
            hub.offer(board.id, hub.user, gown).await;
            to = (MoveTo::Offered(hub.user), hub.user);
        }
        hub.fake.set_run_behaviour(RunBehaviour::Hangs);
        hub.deployer.start_runner();
        let run = going_run(&hub, board.id).await;
        hub.store.hold(held, 1);
        let by = if out { gown } else { hub.user };
        let deployer = hub.deployer.clone();
        let deleting = tokio::spawn(async move { deployer.delete_space(board.id, Some(by)).await });
        hub.until("the deletion to be held", || async {
            hub.clock.advance(Duration::from_millis(500));
            hub.store.held(held) == 1
        })
        .await;
        let moved = hub.move_space(board.id, to.0, to.1).await.unwrap();
        hub.store.let_go(held);
        hub.until("the deletion to answer", || async {
            hub.clock.advance(Duration::from_millis(500));
            deleting.is_finished()
        })
        .await;
        let refused = deleting.await.unwrap().unwrap_err();
        assert_eq!(refused.code, ErrorCode::ConflictRevision, "{out} {held}");
        assert_eq!(hub.reload(board.id).await, moved, "{out} {held}");
        assert!(hub.events.last("space.deleted").is_none());
        let state = hub.deployer.run(run.id).await.unwrap().state;
        let ended = held == "delete_space_leaving";
        assert_eq!(state == RunState::Cancelled, ended, "{out} {held}");
    }
}

/// Every way to a unit, for a service and a job whose schedule is due.
async fn nothing_starts(hub: &Hub, ingest: &Space, board: &Space) {
    let admin = hub.administrator("operator").await;
    // `sales` stays a space of its account: what this node does for a
    // personal space it still does.
    let sales = service(hub, "sales").await;
    let before = started(hub);

    let next = Hub::on(hub.host.clone(), config());
    let places = Arc::new(Places::default());
    next.dispatcher
        .place_with(places.clone(), Arc::new(|_, _| {}));
    next.deployer.number_specs();

    // What a starting node is told to run.
    let specs = next.deployer.wanted_specs().await.unwrap();
    let told: Vec<SpaceId> = specs.wanted.iter().map(|(space, _)| *space).collect();
    assert_eq!(told, [sales.id], "the specs of a starting node");
    assert!(specs.failed.is_empty(), "{:?}", specs.failed);
    assert!(specs.platform_changed.is_empty() && specs.stopped.is_empty());
    assert!(specs.moving.is_empty());
    for space in [ingest.id, board.id] {
        assert!(
            next.deployer.wanted_spec(space).await.unwrap().is_none(),
            "the spec of one space"
        );
    }

    // What gives the dispatcher a spec again.
    for space in [ingest.id, board.id] {
        next.deployer.respec(space).await;
        next.deployer.converge(space).await;
        assert!(next.dispatcher.status(space).is_none(), "a spec was given");
    }

    // What a person asks for.
    for space in [ingest.id, board.id] {
        // Before anything else that refuses: a job is not restarted, and
        // a service has no runs.
        assert_elsewhere("a restart", next.deployer.restart(space, hub.user).await);
        assert_elsewhere(
            "a run",
            next.deployer.request_run(space, Some(hub.user)).await,
        );
    }
    assert_elsewhere(
        "a secret",
        next.deployer
            .set_secret(ingest.id, hub.user, "TOKEN", "x", true)
            .await,
    );
    assert_elsewhere(
        "a rollback",
        next.deployer
            .activate_version(
                ingest.id,
                hub.user,
                1,
                false,
                openseat_deploy::Asked::by_the_hub(),
            )
            .await,
    );
    let version = hub.active_version(ingest.id).await;
    assert_elsewhere(
        "a deployment",
        next.deployer
            .create_deployment(ingest.id, version.bundle_id, hub.user, false)
            .await,
    );

    // A schedule that is due.
    let now = hub.now();
    assert!(
        hub.store
            .schedule(board.id)
            .await
            .unwrap()
            .is_some_and(|row| row.mark < now)
    );
    next.deployer.start_runner();
    let tick = next.deployer.tick_schedules().await.unwrap();
    assert!(tick.started.is_empty(), "a due schedule: {tick:?}");
    assert_eq!((tick.missed, tick.refused), (0, 0), "{tick:?}");

    // A rebuild of the two alone, and of every space.
    for request in [
        RebuildRequest {
            spaces: vec![ingest.name.clone(), board.name.clone()],
            ..RebuildRequest::default()
        },
        RebuildRequest {
            all: true,
            ..RebuildRequest::default()
        },
    ] {
        let all = request.all;
        let rebuild = next
            .deployer
            .start_rebuild(admin, request, &|_| true, &|_| true, &|_| true)
            .await
            .expect("a rebuild is not refused as a whole");
        next.until("the rebuild to end", || async {
            next.deployer
                .rebuild(rebuild.id)
                .await
                .unwrap()
                .unwrap()
                .state
                != RebuildState::Running
        })
        .await;
        let rebuild = next.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
        for row in &rebuild.spaces {
            if row.space == sales.name {
                assert!(all);
                assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
            } else {
                assert_eq!(row.state, RebuildSpaceState::Skipped, "a rebuild: {row:?}");
                assert_eq!(row.reason.as_deref(), Some(OWNER_NOT_KNOWN));
            }
        }
        assert_eq!(rebuild.spaces.len(), if all { 3 } else { 2 });
    }

    work(&next).await;
    let mut claimed = places.claimed.lock().unwrap().clone();
    claimed.dedup();
    assert_eq!(claimed, [sales.id], "the places asked for");
    let (instances, runs) = started(hub);
    // The rebuild of `sales`.
    assert_eq!((instances, runs), (before.0 + 1, before.1));
    for space in [ingest, board] {
        let kinds: Vec<String> = hub
            .store
            .list_unfinished_deployments()
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.space_id == space.id)
            .map(|row| row.id.to_string())
            .collect();
        assert!(kinds.is_empty(), "{kinds:?}");
    }
}

/// An owner that a later release wrote and this one cannot read: this
/// release never runs such a space, whatever it learns to run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_of_an_unknown_kind_of_owner_is_still_never_started() {
    let hub = Hub::new().await;
    hub.clock.move_wall(ms("2026-12-01T06:50:00Z") - hub.now());
    let ingest = service(&hub, "ingest").await;
    let board = job(&hub, "board", "[job]\nschedule = \"0 7 * * *\"\n").await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    hub.give_to_an_unknown_owner(board.id).await;
    hub.clock.advance(Duration::from_secs(11 * 60));
    nothing_starts(&hub, &ingest, &board).await;
}

/// The node that runs a space when it is given away stops it at the next
/// look at its spec, by either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_runs_of_a_space_given_away_is_stopped_at_the_next_look() {
    let hub = Hub::new().await;
    let ingest = service(&hub, "ingest").await;
    let other = service(&hub, "other").await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    hub.give_to_an_unknown_owner(other.id).await;
    let starts = hub.starts();
    assert!(hub.stops().is_empty());
    hub.deployer.respec(ingest.id).await;
    hub.until("`ingest` to be stopped", || async {
        hub.stops().len() == 1 && hub.dispatcher.status(ingest.id).is_none()
    })
    .await;
    hub.deployer.converge(other.id).await;
    hub.until("`other` to be stopped", || async {
        hub.stops().len() == 2 && hub.dispatcher.status(other.id).is_none()
    })
    .await;
    work(&hub).await;
    assert_eq!(hub.starts(), starts);
}

/// A run that waits stays queued, one that is going is neither started
/// again nor ended, and a schedule keeps its mark and its next time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_waiting_is_left_for_a_newer_node() {
    let hub = Hub::new().await;
    hub.clock.move_wall(ms("2026-12-01T06:50:00Z") - hub.now());
    let schedule = "[job]\nschedule = \"0 7 * * *\"\nconcurrency = \"queue\"\n";
    let board = job(&hub, "board", schedule).await;
    let ingest = job(&hub, "ingest", "").await;
    // `ingest` has a run going, of this member; `board` one that waits.
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.deployer.start_runner();
    let going = hub
        .deployer
        .request_run(ingest.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to be going", || async {
        hub.fake.running_runs() == vec![going.id] && hub.backend.looked_at(going.id)
    })
    .await;
    hub.deployer.release_runs();
    hub.until("the task of the run to stop", || async {
        hub.clock.advance(Duration::from_millis(500));
        !hub.deployer.run_in_hand(going.id)
    })
    .await;
    let quiet = Hub::on(hub.host.clone(), config());
    let queued = quiet
        .deployer
        .request_run(board.id, Some(hub.user))
        .await
        .unwrap();
    // Works out the next time of the schedule.
    assert!(
        quiet
            .deployer
            .tick_schedules()
            .await
            .unwrap()
            .started
            .is_empty()
    );
    hub.give_to_an_unknown_owner(board.id).await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    let row = |id| {
        let store = Arc::clone(&hub.store);
        async move { store.run(id).await.unwrap().unwrap() }
    };
    let (queued, going) = (row(queued.id).await, row(going.id).await);
    assert_eq!(queued.state, RunState::Queued);
    assert_eq!(going.state, RunState::Running);
    let due = hub.store.schedule(board.id).await.unwrap().unwrap();
    assert!(due.next_at.is_some());
    let runs = hub.fake.run_specs().len();

    hub.clock.advance(Duration::from_secs(11 * 60));
    let next = next_node(&hub);
    let report = next.deployer.resume_runs().await.unwrap();
    assert!(report.watched.is_empty(), "{report:?}");
    let mut left = report.left.clone();
    left.sort();
    let mut both = vec![going.id, queued.id];
    both.sort();
    assert_eq!(left, both);
    let tick = next.deployer.tick_schedules().await.unwrap();
    assert!(tick.started.is_empty(), "{tick:?}");
    work(&next).await;

    assert_eq!(row(queued.id).await, queued, "neither started nor failed");
    assert_eq!(row(going.id).await, going, "neither started nor ended");
    assert_eq!(hub.fake.run_specs().len(), runs);
    assert_eq!(hub.fake.running_runs(), vec![going.id]);
    assert_eq!(
        hub.store.schedule(board.id).await.unwrap().unwrap(),
        due,
        "a newer node finds the schedule due"
    );
    // The scheduler that takes over works every next time out again; the
    // mark, from which a newer node does the same, stays.
    hub.store.forget_schedule_nexts().await.unwrap();
    next.deployer.tick_schedules().await.unwrap();
    let after = hub.store.schedule(board.id).await.unwrap().unwrap();
    assert_eq!((after.mark, after.last_run_id), (due.mark, due.last_run_id));

    // A person's account owns it again: the run that waited starts.
    openseat_store::testing_galaxies::write_owners(
        &hub.store.inner,
        board.id,
        Some(hub.user),
        None,
    )
    .await
    .unwrap();
    next.until("the run to start", || async {
        next.clock.advance(Duration::from_millis(500));
        hub.fake.running_runs().contains(&queued.id)
    })
    .await;
}

/// A node that joins as the successor of a newer member is given that
/// member's runs: of a space of an unknown owner it takes none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_members_run_of_a_space_of_an_unknown_owner_is_not_taken_over() {
    let hub = Hub::new().await;
    let board = job(&hub, "board", "").await;
    let sales = job(&hub, "sales", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.deployer.start_runner();
    let mut going: Vec<Run> = Vec::new();
    for space in [&board, &sales] {
        let run = hub
            .deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap();
        hub.until("the run to be going", || async {
            hub.fake.running_runs().contains(&run.id) && hub.backend.looked_at(run.id)
        })
        .await;
        going.push(hub.deployer.run(run.id).await.unwrap());
    }
    hub.give_to_an_unknown_owner(board.id).await;

    // The process is another member now, as after a rejoin.
    assert!(
        hub.store
            .leave_member(&NodeId("node-1".to_owned()), true)
            .await
            .unwrap()
    );
    join_member_as(&hub.store.inner, "node-1b", "node-1", true).await;
    going[0] = hub.deployer.run(going[0].id).await.unwrap();
    hub.deployer.set_member("node-1b");
    let taking = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.take_back_member("node-1").await })
    };
    hub.until("the runs to be taken back", || async {
        hub.clock.advance(Duration::from_millis(500));
        taking.is_finished()
    })
    .await;
    let report = taking.await.unwrap();
    work(&hub).await;
    assert_eq!(
        hub.deployer.run(going[0].id).await.unwrap(),
        going[0],
        "the run of the space of an unknown owner, {report:?}"
    );
    assert_eq!(
        report.kept,
        [going[1].id],
        "the personal space's: {report:?}"
    );
    assert!(report.stopped.is_empty(), "{report:?}");
    assert!(hub.deployer.run_in_hand(going[1].id));
    assert!(!hub.deployer.run_in_hand(going[0].id));
    assert!(hub.fake.running_runs().contains(&going[0].id));

    // Nor is it taken over as the run of a member that left (a run whose
    // unit outlives its member).
    assert_eq!(going[0].node_id, "node-1");
    assert_eq!(
        hub.deployer.take_over_run(&going[0]).await,
        TakeOver::Unknown,
        "a later pass asks again"
    );
    assert_eq!(hub.deployer.run(going[0].id).await.unwrap(), going[0]);
}

/// The space is given away between a request's first look at it and its
/// write: the store would take the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_refused_when_the_space_is_given_away_during_the_request() {
    let hub = Hub::new().await;
    let board = job(&hub, "board", "").await;
    hub.store.hold("version", 1);
    let asked = {
        let (deployer, user) = (hub.deployer.clone(), hub.user);
        tokio::spawn(async move { deployer.request_run(board.id, Some(user)).await })
    };
    hub.until("the request to read the version", || async {
        hub.store.held("version") == 1
    })
    .await;
    hub.give_to_an_unknown_owner(board.id).await;
    hub.store.let_go("version");
    assert_elsewhere("the request", asked.await.unwrap());
    assert!(
        hub.store
            .list_runs(board.id, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

/// The space is given away while a pass of the runner looks at its run,
/// and while the run is taken: it waits, queued, and nothing starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_waits_when_the_space_is_given_away_during_a_pass() {
    for held in ["version", "take_run"] {
        let hub = Hub::new().await;
        let board = job(&hub, "board", "").await;
        let queued = hub
            .deployer
            .request_run(board.id, Some(hub.user))
            .await
            .unwrap();
        let taken = hub.store.calls("take_run");
        hub.store.hold(held, 1);
        hub.deployer.start_runner();
        hub.until("the pass to be held", || async {
            hub.store.held(held) == 1
        })
        .await;
        hub.give_to_an_unknown_owner(board.id).await;
        hub.store.let_go(held);
        hub.until("the run to wait", || async {
            hub.clock.advance(Duration::from_millis(500));
            !hub.deployer.run_in_hand(queued.id)
                && hub.deployer.run(queued.id).await.unwrap().state == RunState::Queued
        })
        .await;
        work(&hub).await;
        let run = hub.deployer.run(queued.id).await.unwrap();
        assert_eq!(run.state, RunState::Queued, "held at `{held}`: {run:?}");
        assert!(hub.fake.run_specs().is_empty(), "held at `{held}`");
        if held == "version" {
            assert_eq!(hub.store.calls("take_run"), taken, "the run was taken");
        }
    }
}

/// The deployment of a space that is given away while it is built ends
/// with the refusal: nothing is started, and nothing is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_stops_when_the_space_is_given_away_while_it_is_built() {
    let hub = Hub::new().await;
    let ingest = service(&hub, "ingest").await;
    let before = started(&hub);
    hub.backend.hold_prepare(true);
    let changed = format!("{UV_LOCK}\n# another\n");
    let project = project("ingest", "");
    let begun = hub
        .begin(
            ingest.id,
            &[
                ("openseat.toml", &project),
                ("main.py", "# two\n"),
                ("uv.lock", &changed),
            ],
        )
        .await;
    let building = hub.backend.prepares_begun();
    hub.until("the build", || async {
        hub.backend.prepares_begun() > building || building > 1
    })
    .await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    hub.backend.hold_prepare(false);
    let ended: Deployment = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::NodeSpaceElsewhere));
    work(&hub).await;
    assert_eq!(started(&hub), before);
    let bundle = ended.bundle_id.unwrap();
    assert!(hub.store.bundle(bundle).await.unwrap().is_some());
    assert!(hub.layout.bundle(ingest.id, bundle).is_dir());
    assert_eq!(
        hub.reload(ingest.id).await.active_version_id,
        ingest.active_version_id
    );
}

/// The render of a document's deployment is a run like any other: its
/// space is asked for right before the run is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_is_not_queued_when_the_space_is_given_away_before_it() {
    let hub = Hub::new().await;
    let board = document(&hub, "board").await;
    let runs = hub.store.calls("insert_run");
    hub.store.hold("holder_of", 1);
    let project = job_project("board", "quarto", "");
    let begun = hub
        .begin(
            board.id,
            &[("openseat.toml", &project), ("report.qmd", "# Two\n")],
        )
        .await;
    hub.until("the render to be asked for", || async {
        hub.store.held("holder_of") == 1
    })
    .await;
    hub.give_to_an_unknown_owner(board.id).await;
    hub.store.let_go("holder_of");
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.error_code, Some(ErrorCode::NodeSpaceElsewhere));
    assert_eq!(hub.store.calls("insert_run"), runs);
}

/// A change accepted before the space was given away does not start its
/// instances again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_stops_when_the_space_is_given_away_before_it_is_made() {
    let hub = Hub::new().await;
    let ingest = service(&hub, "ingest").await;
    let starts = hub.starts();
    hub.store.hold("update_change", 1);
    let change = hub.deployer.restart(ingest.id, hub.user).await.unwrap();
    hub.until("the change to begin", || async {
        hub.store.held("update_change") == 1
    })
    .await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    hub.store.let_go("update_change");
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::NodeSpaceElsewhere));
    work(&hub).await;
    assert_eq!(hub.starts(), starts);
}

/// Stopping a backend cancels the runs that wait for it, but for those of
/// a space of an unknown owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_backend_leaves_the_waiting_runs_of_a_space_of_an_unknown_owner() {
    let hub = Hub::new().await;
    let board = job(&hub, "board", "").await;
    let sales = job(&hub, "sales", "").await;
    let mut waiting = Vec::new();
    for space in [&board, &sales] {
        waiting.push(
            hub.deployer
                .request_run(space.id, Some(hub.user))
                .await
                .unwrap(),
        );
    }
    hub.give_to_an_unknown_owner(board.id).await;
    hub.store
        .sync_backends(&[(DEFAULT.to_owned(), "process".to_owned())], hub.now())
        .await
        .unwrap();
    hub.deployer
        .set_backend_state(DEFAULT, BackendState::Stopped, hub.user)
        .await
        .unwrap();
    let state = async |run: &Run| hub.deployer.run(run.id).await.unwrap().state;
    assert_eq!(state(&waiting[1]).await, RunState::Cancelled);
    assert_eq!(state(&waiting[0]).await, RunState::Queued);
    // Nor does the runner end it, as it ends the other runs of a stopped
    // backend, and those whose version is no longer kept.
    hub.on_the_database(&format!(
        "UPDATE runs SET version_id = '{}' WHERE id = '{}'",
        VersionId::new(),
        waiting[0].id
    ))
    .await;
    hub.deployer.start_runner();
    work(&hub).await;
    assert_eq!(state(&waiting[0]).await, RunState::Queued);
}

/// A start says which spaces do not run because their backend is stopped.
/// A space of an unknown owner is not among them: a newer node says it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_reports_nothing_about_a_space_of_an_unknown_owner() {
    let hub = Hub::new().await;
    let ingest = service(&hub, "ingest").await;
    let sales = service(&hub, "sales").await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    hub.store
        .sync_backends(&[(DEFAULT.to_owned(), "process".to_owned())], hub.now())
        .await
        .unwrap();
    hub.store
        .set_backend_state(DEFAULT, BackendState::Stopped, None, hub.now())
        .await
        .unwrap();
    let next = Hub::on(hub.host.clone(), config());
    let specs = next.deployer.wanted_specs().await.unwrap();
    assert!(specs.wanted.is_empty());
    assert_eq!(specs.stopped, [sales.id]);
}

/// A firing that is due when the space is given away, between the
/// scheduler's look at the space and its write, stays due.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_firing_stays_due_when_the_space_is_given_away_during_the_look() {
    let hub = Hub::new().await;
    hub.clock.move_wall(ms("2026-12-01T06:50:00Z") - hub.now());
    let board = job(
        &hub,
        "board",
        "[job]\nschedule = \"0 7 * * *\"\nmissed = \"run_once\"\n",
    )
    .await;
    hub.deployer.tick_schedules().await.unwrap();
    let due = hub.store.schedule(board.id).await.unwrap().unwrap();
    // An hour late: a refusal of `concurrency` or a limit would be the end
    // of the firing now.
    hub.clock.advance(Duration::from_secs(70 * 60));
    hub.store.hold("version", 1);
    let tick = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.tick_schedules().await })
    };
    hub.until("the look to be held", || async {
        hub.store.held("version") == 1
    })
    .await;
    hub.give_to_an_unknown_owner(board.id).await;
    hub.store.let_go("version");
    let report = tick.await.unwrap().unwrap();
    assert!(report.started.is_empty(), "{report:?}");
    assert_eq!((report.refused, report.missed), (0, 0), "{report:?}");
    assert_eq!(hub.store.schedule(board.id).await.unwrap().unwrap(), due);
    assert!(hub.events.kinds("schedule.firing").is_empty());
}

/// The same for a firing that starts no run: of a schedule that is paused,
/// of a job with no version, and one that is late and not made up for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_firing_that_starts_no_run_stays_due_when_the_space_is_given_away() {
    for why in ["paused", "no_version", "late"] {
        let hub = Hub::new().await;
        hub.clock.move_wall(ms("2026-12-01T06:50:00Z") - hub.now());
        let board = job(
            &hub,
            "board",
            "[job]\nschedule = \"0 7 * * *\"\nmissed = \"skip\"\n",
        )
        .await;
        match why {
            "paused" => {
                hub.deployer
                    .pause_schedule(board.id, hub.user, true)
                    .await
                    .unwrap();
            }
            "no_version" => {
                hub.on_the_database("UPDATE spaces SET active_version_id = NULL")
                    .await;
            }
            _ => {}
        }
        hub.store.forget_schedule_nexts().await.unwrap();
        let due = hub.store.schedule(board.id).await.unwrap().unwrap();
        hub.clock.advance(Duration::from_secs(70 * 60));
        hub.store.hold("set_schedule_next", 1);
        let tick = {
            let deployer = hub.deployer.clone();
            tokio::spawn(async move { deployer.tick_schedules().await })
        };
        hub.until("the look to be held", || async {
            hub.store.held("set_schedule_next") == 1
        })
        .await;
        hub.give_to_an_unknown_owner(board.id).await;
        hub.store.let_go("set_schedule_next");
        let report = tick.await.unwrap().unwrap();
        assert!(report.started.is_empty(), "{why}: {report:?}");
        assert_eq!((report.refused, report.missed), (0, 0), "{why}: {report:?}");
        let after = hub.store.schedule(board.id).await.unwrap().unwrap();
        assert_eq!(after.mark, due.mark, "{why}");
        assert!(hub.events.kinds("schedule.firing").is_empty(), "{why}");
    }
}

/// A deployment of a space whose owner is no longer known when its work
/// begins builds nothing: the store refuses the first write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_builds_nothing_when_the_owner_is_unknown_before_it() {
    let hub = Hub::new().await;
    let ingest = hub.space("ingest").await;
    hub.store.hold("update_deployment", 1);
    let begun = hub
        .begin(ingest.id, &fastapi_files(&project("ingest", ""), MAIN_PY))
        .await;
    hub.until("the deployment to begin", || async {
        hub.store.held("update_deployment") == 1
    })
    .await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    hub.store.let_go("update_deployment");
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.error_code, Some(ErrorCode::NodeSpaceElsewhere));
    assert_eq!(hub.backend.prepares_begun(), 0);
    assert_eq!(hub.starts(), 0);
}

/// The files below `dir`, by their paths.
fn files(dir: &std::path::Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut left = vec![dir.to_owned()];
    while let Some(dir) = left.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                left.push(path);
            } else {
                found.push(path.display().to_string());
            }
        }
    }
    found.sort();
    found
}

/// An environment only `space` may use, unused from now on, with a tree of
/// it that a rebuild replaced.
async fn private_environment(hub: &Hub, space: SpaceId, key: &str) -> Environment {
    let environment = Environment {
        id: openseat_types::id::EnvironmentId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        key: key.repeat(64),
        kind: EnvironmentKind::PythonUv,
        private_space_id: Some(space),
        state: EnvironmentState::Ready,
        size: None,
        last_used_at: hub.now(),
        backend: Some(DEFAULT.to_owned()),
        image_id: None,
    };
    hub.store.insert_environment(&environment).await.unwrap();
    let old = openseat_types::paths::tree_name(&environment.key, Some(1));
    for tree in [&environment.key, &old] {
        let dir = hub.layout.environment(tree);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("module.py"), "x").unwrap();
    }
    hub.on_the_database(&format!(
        "INSERT INTO old_trees (name, environment_id, became_old_at)
         VALUES ('{old}', '{}', {})",
        environment.id,
        hub.now()
    ))
    .await;
    environment
}

/// What the clean-up may take of one service, one document and one job.
struct Old {
    service: Space,
    document: Space,
    job: Space,
    /// An environment only the service may use.
    environment: Environment,
    /// The upload nobody deployed.
    stray: BundleId,
}

impl Old {
    /// Three versions, an upload nobody deployed, three outputs, an output
    /// no record names, three runs and a private environment, with
    /// settings that then keep one of each.
    async fn make(hub: &Hub, names: [&str; 3], key: &str) -> Self {
        let service = hub.space(names[0]).await;
        let project = project(names[0], "[retention]\nversions_kept = 5\n");
        for main in ["# one\n", "# two\n", "# three\n"] {
            hub.deploy(service.id, &fastapi_files(&project, main)).await;
        }
        let stray = hub
            .upload(service.id, &fastapi_files(&project, "# never deployed\n"))
            .await;
        let document = document(hub, names[1]).await;
        let job = job(hub, names[2], "").await;
        for space in [&document, &job] {
            for _ in 0..3 {
                let run = hub
                    .deployer
                    .request_run(space.id, Some(hub.user))
                    .await
                    .unwrap();
                assert_eq!(hub.run_ended(run.id).await.state, RunState::Succeeded);
            }
        }
        let orphan = hub
            .layout
            .output(document.id, openseat_types::id::OutputId::new());
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("index.html"), "left").unwrap();
        for id in [service.id, document.id, job.id] {
            let mut space = hub.reload(id).await;
            space.settings.retention.versions_kept = Some(1);
            space.settings.retention.outputs_kept = Some(1);
            space.settings.retention.runs_kept = Some(1);
            hub.store.update_space(&space).await.unwrap();
        }
        let environment = private_environment(hub, service.id, key).await;
        Self {
            service: hub.reload(service.id).await,
            document: hub.reload(document.id).await,
            job: hub.reload(job.id).await,
            environment,
            stray,
        }
    }

    /// Versions, files of bundles, outputs, files of outputs, runs, and
    /// whether the environment is there, row, files and old tree.
    async fn left(&self, hub: &Hub) -> (usize, usize, usize, usize, usize, [bool; 3]) {
        let bundles = hub.layout.bundle(self.service.id, BundleId::new());
        (
            hub.store
                .list_versions(self.service.id)
                .await
                .unwrap()
                .len(),
            files(bundles.parent().unwrap()).len(),
            hub.store
                .list_outputs(self.document.id)
                .await
                .unwrap()
                .len(),
            files(&hub.layout.outputs(self.document.id)).len(),
            hub.store
                .list_runs(self.job.id, None, 50)
                .await
                .unwrap()
                .len(),
            [
                hub.store
                    .environment(self.environment.id)
                    .await
                    .unwrap()
                    .is_some(),
                !files(&hub.layout.environment(&self.environment.key)).is_empty(),
                !files(&hub.layout.environment_tree(&self.environment.key, Some(1))).is_empty(),
            ],
        )
    }
}

/// A month later the clean-up takes from a galaxy's spaces what it may, as
/// from a personal one's, and nothing from those of an unknown owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_of_a_space_of_an_unknown_owner_is_swept() {
    let hub = Hub::new().await;
    let theirs = Old::make(&hub, ["ingest", "board", "ingest-job"], "a").await;
    let ours = Old::make(&hub, ["sales", "other", "sales-job"], "b").await;
    let before = theirs.left(&hub).await;
    assert_eq!(before, ours.left(&hub).await, "both begin with the same");
    let analytics = hub.newer_galaxy("analytics").await;
    for space in [&ours.service, &ours.document, &ours.job] {
        hub.give(space.id, analytics).await;
    }
    for space in [&theirs.service, &theirs.document, &theirs.job] {
        hub.give_to_an_unknown_owner(space.id).await;
    }
    // An upload that turned out to be of no use is not taken back either.
    for (old, there) in [(&theirs, true), (&ours, false)] {
        hub.deployer
            .bundles()
            .discard(old.service.id, old.stray)
            .await
            .unwrap();
        assert_eq!(hub.store.bundle(old.stray).await.unwrap().is_some(), there);
    }
    // The old tree goes some days after it was replaced, the environment
    // a month after it was last used.
    for days in [10, 31, 31] {
        hub.clock
            .advance(Duration::from_millis(u64::try_from(days * DAY).unwrap()));
        let report = hub.deployer.run_once(hub.now()).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    assert_eq!(
        theirs.left(&hub).await,
        before,
        "a space of an unknown owners"
    );
    let (versions, bundles, outputs, output_files, runs, environment) = ours.left(&hub).await;
    // The same clean-up took the same things of the galaxy's spaces.
    assert!(versions < before.0, "versions");
    assert!(bundles < before.1, "bundles");
    assert!(outputs < before.2, "outputs");
    assert!(output_files < before.3, "files of outputs");
    assert!(runs < before.4, "runs");
    assert_eq!(environment, [false; 3], "the private environment");
}

/// An environment nothing built on a backend cannot be removed: the log
/// says so once, not at every clean-up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_without_a_backend_is_kept_at_every_clean_up() {
    let hub = Hub::new().await;
    let environment = Environment {
        id: openseat_types::id::EnvironmentId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        key: "a".repeat(64),
        kind: EnvironmentKind::PythonUv,
        private_space_id: None,
        state: EnvironmentState::Ready,
        size: None,
        last_used_at: hub.now(),
        backend: None,
        image_id: None,
    };
    hub.store.insert_environment(&environment).await.unwrap();
    let said = Said::default();
    let _guard = tracing::subscriber::set_default(said.clone());
    for days in [31, 32, 33] {
        let report = hub.deployer.run_once(hub.now() + days * DAY).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.environments, 0);
    }
    assert!(
        hub.store
            .environment(environment.id)
            .await
            .unwrap()
            .is_some()
    );
    let said = said.0.lock().unwrap().clone();
    let about: Vec<&String> = said
        .iter()
        .filter(|line| line.contains("no backend is recorded for it"))
        .collect();
    assert_eq!(about.len(), 1, "{said:?}");
}

/// The messages of the log, in order.
#[derive(Clone, Default)]
struct Said(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Said {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        self.0.lock().unwrap().push(text.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Nobody's account stands for a galaxy: no approval is complete, whoever
/// it names, and nothing an account does records one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_account_approves_for_a_galaxys_space() {
    let hub = Hub::new().await;
    let admin = hub.administrator("operator").await;
    let ingest = service(&hub, "ingest").await;
    let version = ingest.active_version_id;
    let approved = hub.store.space_hub(ingest.id).await.unwrap().approved;
    assert_eq!(approved.by, Some(hub.user));
    let whole = approval::everything(&ingest, hub.user, hub.now());
    assert!(approval::is_approved(&whole, &ingest, version));
    assert!(approval::has_complete_approval(&whole, &ingest));

    let analytics = hub.newer_galaxy("analytics").await;
    hub.give(ingest.id, analytics).await;
    let given = hub.reload(ingest.id).await;
    hub.give_to_an_unknown_owner(ingest.id).await;
    let unknown = hub.reload(ingest.id).await;
    for space in [given, unknown] {
        for account in [hub.user, admin] {
            let whole = approval::everything(&space, account, hub.now());
            assert!(!approval::is_approved(&whole, &space, version));
            assert!(!approval::has_complete_approval(&whole, &space));
            for part in [Part::Version, Part::Settings, Part::Secrets] {
                assert_eq!(
                    approval::after_change(&approved, &space, account, part, hub.now()),
                    None
                );
                approval::record(&*hub.store, &space, account, part, hub.now())
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            hub.store.space_hub(ingest.id).await.unwrap().approved,
            approved,
            "nothing was recorded"
        );
    }
}

/// Asks for a run of the space and waits until the runner watches it.
async fn going_run(hub: &Hub, space: SpaceId) -> Run {
    let run = hub
        .deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to be going", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.fake.running_runs().contains(&run.id) && hub.backend.looked_at(run.id)
    })
    .await;
    hub.deployer.run(run.id).await.unwrap()
}

/// The deletion of a space of an unknown owner is refused before a run of it, which
/// may be a newer node's, is cancelled: also when the space is given away
/// at the deletion's last read, after it waited for the gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_of_a_space_of_an_unknown_owner_ends_none_of_its_runs() {
    for meanwhile in [false, true] {
        let hub = Hub::new().await;
        let board = job(&hub, "board", "").await;
        hub.fake.set_run_behaviour(RunBehaviour::Hangs);
        hub.deployer.start_runner();
        let run = going_run(&hub, board.id).await;
        if meanwhile {
            hub.store.hold("remains_of", 1);
        } else {
            hub.give_to_an_unknown_owner(board.id).await;
        }
        let deleting = {
            let (deployer, user) = (hub.deployer.clone(), hub.user);
            tokio::spawn(async move { deployer.delete_space(board.id, Some(user)).await })
        };
        if meanwhile {
            hub.until("the deletion to be held", || async {
                hub.store.held("remains_of") == 1
            })
            .await;
            hub.give_to_an_unknown_owner(board.id).await;
            hub.store.let_go("remains_of");
        }
        hub.until("the deletion to answer", || async {
            hub.clock.advance(Duration::from_millis(500));
            deleting.is_finished()
        })
        .await;
        assert_elsewhere("a deletion", deleting.await.unwrap());
        assert_eq!(
            hub.deployer.run(run.id).await.unwrap(),
            run,
            "given away meanwhile: {meanwhile}"
        );
        assert_eq!(hub.fake.running_runs(), [run.id]);
    }
}

/// The runs a start left for a newer node name this member still: they
/// take no room of `limits.concurrent_runs`, and the deadline of a drain
/// does not cancel them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runs_left_for_a_newer_node_take_no_room_and_are_not_stopped() {
    let mut limits = config();
    limits.runs.concurrent = 4;
    limits.runs.per_space = 4;
    let hub = Hub::with(limits.clone()).await;
    let board = job(&hub, "board", "[job]\nconcurrency = \"allow\"\n").await;
    let sales = job(&hub, "sales", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.deployer.start_runner();
    let mut left = Vec::new();
    for _ in 0..4 {
        left.push(going_run(&hub, board.id).await);
    }
    hub.deployer.release_runs();
    hub.give_to_an_unknown_owner(board.id).await;

    let next = Hub::on(hub.host.clone(), limits);
    let report = next.deployer.resume_runs().await.unwrap();
    assert_eq!(report.left.len(), 4, "{report:?}");
    next.deployer.start_runner();
    let ours = going_run(&next, sales.id).await;
    assert_eq!(next.deployer.stop_own_work().await, 1, "the run of `sales`");
    assert_eq!(next.run_ended(ours.id).await.state, RunState::Cancelled);
    for run in left {
        assert_eq!(next.deployer.run(run.id).await.unwrap(), run);
        assert!(hub.fake.running_runs().contains(&run.id));
    }
}

/// A render that waits when its space is given away can start on no node,
/// since only this process has its version. It ends as refused, and its
/// deployment with it, which lets the space go. A space that cannot be
/// read ends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_that_waits_ends_when_its_space_is_given_away() {
    let mut limits = config();
    limits.runs.concurrent = 1;
    let hub = Hub::with(limits).await;
    let board = document(&hub, "board").await;
    let sales = job(&hub, "sales", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let before = going_run(&hub, sales.id).await;
    let project = job_project("board", "quarto", "");
    let files = [
        ("openseat.toml", project.as_str()),
        ("report.qmd", "# Two\n"),
    ];
    let begun = hub.begin(board.id, &files).await;
    let render = async || {
        let runs = hub.store.list_unfinished_runs().await.unwrap();
        runs.into_iter().find(|run| run.space_id == board.id)
    };
    hub.until("the render to wait", || async { render().await.is_some() })
        .await;
    let render = render().await.unwrap();
    assert_eq!(render.state, RunState::Queued);
    hub.unreadable(board.id).await;
    work(&hub).await;
    assert_eq!(hub.deployer.run(render.id).await.unwrap(), render);
    hub.readable(board.id).await;

    hub.give_to_an_unknown_owner(board.id).await;
    let ended = hub.finish_as_time_passes(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::NodeSpaceElsewhere));
    let run = hub.deployer.run(render.id).await.unwrap();
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.reason, Some(ErrorCode::NodeSpaceElsewhere));
    assert_eq!(hub.fake.running_runs(), [before.id]);

    // The space is free for the next deployment.
    hub.give_back(board.id).await;
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    assert!(
        hub.fake
            .end_run(before.id, openseat_types::spec::RunEnd::Failed, Some(1))
    );
    let again = hub.begin(board.id, &files).await;
    hub.finish_as_time_passes(again.id).await;
}

/// A space whose row cannot be read keeps its own environment and old
/// tree at a clean-up, and no other space's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_cannot_be_read_holds_up_no_clean_up_of_another() {
    let hub = Hub::new().await;
    let broken = hub.space("ingest").await;
    let good = hub.space("sales").await;
    let kept = private_environment(&hub, broken.id, "a").await;
    let gone = private_environment(&hub, good.id, "b").await;
    // An archive under `held/` that no row names, long ago.
    let stray = |space: &Space| {
        let id = openseat_types::id::ForeignBundleId::new();
        let path = hub.layout.held(space.id, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(365 * 86_400))
            .unwrap();
        path
    };
    let (kept_file, gone_file) = (stray(&broken), stray(&good));
    hub.unreadable(broken.id).await;
    let old = |key: &str| hub.layout.environment_tree(key, Some(1));
    hub.clock
        .advance(Duration::from_millis(u64::try_from(10 * DAY).unwrap()));
    hub.deployer.run_once(hub.now()).await;
    assert!(old(&kept.key).is_dir());
    assert!(!old(&gone.key).exists(), "the old tree of `sales`");
    assert!(kept_file.exists());
    assert!(!gone_file.exists(), "the file under `held/` of `sales`");
    hub.clock
        .advance(Duration::from_millis(u64::try_from(31 * DAY).unwrap()));
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.environments, 1, "{report:?}");
    let row = async |id| hub.store.environment(id).await.unwrap();
    assert!(row(kept.id).await.is_some());
    assert!(row(gone.id).await.is_none());
    hub.readable(broken.id).await;
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.environments, 1, "{report:?}");
}

/// A stop of a backend says that it could not read a space, and does not
/// cancel the run that waits there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_backend_leaves_a_waiting_run_whose_space_cannot_be_read() {
    let hub = Hub::new().await;
    let board = job(&hub, "board", "").await;
    let waiting = hub
        .deployer
        .request_run(board.id, Some(hub.user))
        .await
        .unwrap();
    hub.store
        .sync_backends(&[(DEFAULT.to_owned(), "process".to_owned())], hub.now())
        .await
        .unwrap();
    hub.unreadable(board.id).await;
    let answer = hub
        .deployer
        .set_backend_state(DEFAULT, BackendState::Stopped, hub.user)
        .await;
    assert_eq!(
        hub.deployer.run(waiting.id).await.unwrap().state,
        RunState::Queued
    );
    assert!(answer.is_err(), "{answer:?}");
}

/// A Hub that stopped, and one on the same host that has ended its
/// deployments and is about to take up its runs: a run of `sales`, and the
/// render of a deployment of `board`. Both are going.
async fn a_render_and_a_run_left_going() -> (Hub, Hub, Run, Run) {
    let hub = Hub::new().await;
    let board = document(&hub, "board").await;
    let sales = job(&hub, "sales", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let project = job_project("board", "quarto", "");
    hub.begin(
        board.id,
        &[("openseat.toml", &project), ("report.qmd", "# Two\n")],
    )
    .await;
    // The render comes first: a start looks at the runs in this order.
    hub.until("the render to be going", || async {
        hub.fake.running_runs().len() == 1
    })
    .await;
    let plain = going_run(&hub, sales.id).await;
    hub.deployer.release_runs();
    let unfinished = hub.store.list_unfinished_runs().await.unwrap();
    let render = unfinished
        .into_iter()
        .find(|run| run.space_id == board.id)
        .unwrap();
    let next = Hub::on(hub.host.clone(), config());
    next.deployer.recover().await.unwrap();
    (hub, next, plain, render)
}

/// The run of an interrupted deployment whose space's row cannot be
/// decoded at the start is neither stopped nor ended: it may be a newer
/// node's. The next start that can read the space ends it. Another run is
/// watched as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_render_of_a_space_that_cannot_be_read_is_not_stopped_at_a_start() {
    let (hub, next, plain, render) = a_render_and_a_run_left_going().await;
    for space in [render.space_id, plain.space_id] {
        hub.unreadable(space).await;
    }
    let reads = next.store.calls("space");
    let report = next.deployer.resume_runs().await.unwrap();
    assert!(report.abandoned.is_empty(), "{report:?}");
    assert_eq!(report.left, [render.id], "{report:?}");
    assert_eq!(report.watched, [plain.id], "{report:?}");
    assert_eq!(hub.deployer.run(render.id).await.unwrap(), render);
    assert!(hub.fake.running_runs().contains(&render.id));
    // Such a row reads the same again: it is not asked for again.
    assert!(next.store.calls("space") - reads < 6);
    next.deployer.release_runs();

    for space in [render.space_id, plain.space_id] {
        hub.readable(space).await;
    }
    let last = Hub::on(hub.host.clone(), config());
    let report = last.deployer.resume_runs().await.unwrap();
    assert_eq!(report.abandoned, [render.id], "{report:?}");
}

/// A database that does not answer for a moment while a start looks at the
/// space of a run leaves no run behind that nothing watches: the space is
/// read again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_failure_of_the_database_at_a_start_leaves_no_run_behind() {
    openseat_deploy::set_end_reread_wait(Some(Duration::from_millis(1)));
    let (hub, next, plain, render) = a_render_and_a_run_left_going().await;
    let fired = next.store.fired("space");
    next.store.arm("space", 3);
    let report = next.deployer.resume_runs().await.unwrap();
    assert_eq!(next.store.fired("space"), fired + 3);
    assert!(report.left.is_empty(), "{report:?}");
    assert_eq!(report.abandoned, [render.id], "{report:?}");
    assert_eq!(report.watched, [plain.id], "{report:?}");
    assert!(!hub.fake.running_runs().contains(&render.id));
}

/// When the database does not answer at all, taking up the runs fails, as
/// it does when their list cannot be read: nothing is stopped or ended.
/// Asked again, every run is taken up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_cannot_read_the_space_of_a_run_fails() {
    openseat_deploy::set_end_reread_wait(Some(Duration::from_millis(1)));
    let (hub, next, plain, render) = a_render_and_a_run_left_going().await;
    let fired = next.store.fired("space");
    next.store.arm("space", 6);
    let error = next.deployer.resume_runs().await.unwrap_err();
    assert_eq!(next.store.fired("space"), fired + 6);
    assert_eq!(error.code, ErrorCode::StorageDatabaseUnavailable);
    assert!(
        error.message.contains("the space of run"),
        "{}",
        error.message
    );
    for run in [&plain, &render] {
        assert_eq!(hub.deployer.run(run.id).await.unwrap(), *run);
        assert!(hub.fake.running_runs().contains(&run.id));
        assert!(!next.deployer.leaves_run(run.id));
    }
    let report = next.deployer.resume_runs().await.unwrap();
    assert_eq!(report.abandoned, [render.id], "{report:?}");
    assert_eq!(report.watched, [plain.id], "{report:?}");
}

/// After a rejoin a render this process still waits for is ended, also
/// when its space was given away: no other node has its version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_render_of_a_space_given_away_ends_after_a_rejoin() {
    let hub = Hub::new().await;
    let board = document(&hub, "board").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let project = job_project("board", "quarto", "");
    hub.begin(
        board.id,
        &[("openseat.toml", &project), ("report.qmd", "# Two\n")],
    )
    .await;
    hub.until("the render to be going", || async {
        hub.fake.running_runs().len() == 1
    })
    .await;
    let render = hub.fake.running_runs()[0];
    hub.give_to_an_unknown_owner(board.id).await;
    assert!(
        hub.store
            .leave_member(&NodeId("node-1".to_owned()), true)
            .await
            .unwrap()
    );
    join_member_as(&hub.store.inner, "node-1b", "node-1", true).await;
    hub.deployer.set_member("node-1b");
    let taking = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.take_back_member("node-1").await })
    };
    hub.until("the render to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        taking.is_finished() && hub.deployer.run(render).await.unwrap().state.is_terminal()
    })
    .await;
    assert!(!hub.fake.running_runs().contains(&render));
}
