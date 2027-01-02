//! Who may put an uploaded program into service, by every road there is,
//! and what the event log says of it (RS6). The program is a crafted ELF
//! file, which the real planner checks and copies; the fake backend stands
//! for its start.

mod common;
#[path = "../../openseat-exec/tests/support/elf_craft.rs"]
mod elf_craft;

use common::*;
use elf_craft::{Craft, craft};
use openseat_content::{DefinitionSource, Limits, Registry};
use openseat_deploy::deployment::DeployFrom;
use openseat_deploy::rebuild::NO_DEPLOY_HERE;
use openseat_deploy::{Asked, BinaryMay, DeployConfig, FollowParts, MayDeployBinary};
use openseat_deploy::{SettingsOutcome, allow_binaries};
use openseat_dispatch::InstanceState;
use openseat_store::model::{
    Change, ChangeState, Deployment, DeploymentState, EnvironmentKind, Integration, NodeId, Source,
};
use openseat_store::repo::{DeploymentRepo, IntegrationRepo, MemberRepo, RunRepo, SpaceRepo};
use openseat_store::testing_postgres::StoreAt;
use openseat_types::api::integrations::{IntegrationKind, Template};
use openseat_types::api::rebuilds::{
    RebuildRequest, RebuildSpace, RebuildSpaceState, RebuildState,
};
use openseat_types::api::sources::FollowStop;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BundleId, IntegrationId, SpaceId, UserId};
use openseat_types::plan::{CheckedBinary, EnvironmentPlan};
use openseat_types::ports::{
    FetchedBundle, FollowGuard, FollowedSource, PollError, PortFuture, SourcePoller,
};
use openseat_types::release::PREBUILT_KINDS_SERIAL;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(300);
const CLIENT: &str = "192.0.2.7";
const CARGO_TOML: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.toml");
const CARGO_LOCK: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.lock");
const MAIN_RS: &str = include_str!("../../../tests/fixtures/rust-std/src/main.rs");

/// The operator's type `mine`, whose plan has this environment and command.
/// Its project file names no program.
fn operators(name: &str, environment: &str, command: &str) -> DefinitionSource {
    let text = format!(
        r#"
content_type(
    name = "{name}", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "request", settings = {{}},
)

def detect(bundle):
    return None

def plan(ctx):
    return service_plan(
        environment = {environment},
        launch = launch(command = ["{command}"], listen = unix_socket()),
        readiness = http_get(path = "/", expect_status = [200], interval = "500ms"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 100),
    )
"#
    );
    DefinitionSource::new(format!("{name}.star"), text)
}

/// The operator's job type `name`.
fn operators_job(name: &str, environment: &str, command: &str) -> DefinitionSource {
    let text = format!(
        r#"
content_type(
    name = "{name}", api_version = 1, definition_version = "1.0.0",
    kind = "job", settings = {{}},
)

def detect(bundle):
    return None

def plan(ctx):
    return job_plan(
        environment = {environment},
        run = run(command = ["{command}"]),
    )
"#
    );
    DefinitionSource::new(format!("{name}.star"), text)
}

fn types() -> Registry {
    let program = "prebuilt_binary(path = \"dist/hello\")";
    let built = "rust_cargo(lockfile = \"Cargo.lock\", bin = \"rust-std\", profile = \"release\")";
    let builtin = |name: &str, text: &str| DefinitionSource::new(name, text);
    Registry::load(
        &[
            builtin(
                "rust.star",
                include_str!("../../openseat-content/builtin/rust.star"),
            ),
            builtin(
                "script-rust.star",
                include_str!("../../openseat-content/builtin/script-rust.star"),
            ),
            builtin(
                "script-python.star",
                include_str!("../../openseat-content/builtin/script-python.star"),
            ),
            operators("mine", program, "{env}/bin/hello"),
            // It has a setting of its own that is named `binary`.
            DefinitionSource::new(
                "own-setting.star",
                operators("own-setting", built, "{env}/bin/rust-std")
                    .text
                    .replace(
                        "settings = {}",
                        "settings = {\"binary\": setting(type = \"string\", default = \"none\")}",
                    ),
            ),
            operators_job("job-other", program, "{env}/bin/other"),
            operators("mine-built", built, "{env}/bin/rust-std"),
            operators("other-file", program, "{bundle}/dist/other"),
            operators("other-name", program, "{env}/bin/other"),
        ],
        Limits::default(),
    )
    .unwrap()
}

fn with_switch(on: bool) -> DeployConfig {
    let mut config = config();
    config.rust.allow_binary = on;
    config
}

/// Answers for accounts, and remembers whom it was asked about.
struct Asks {
    /// What is answered once each, before `answer`.
    first: Mutex<VecDeque<Option<BinaryMay>>>,
    answer: Mutex<Option<BinaryMay>>,
    asked: Mutex<Vec<UserId>>,
}

impl Asks {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            first: Mutex::default(),
            answer: Mutex::new(Some(BinaryMay::Yes)),
            asked: Mutex::default(),
        })
    }

    fn say(&self, answer: Option<BinaryMay>) {
        *self.answer.lock().unwrap() = answer;
        self.asked.lock().unwrap().clear();
    }

    fn asked(&self) -> Vec<UserId> {
        self.asked.lock().unwrap().clone()
    }
}

impl MayDeployBinary for Asks {
    fn may_deploy_binary(
        &self,
        user: UserId,
        _space: SpaceId,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<BinaryMay>> + Send + '_>> {
        self.asked.lock().unwrap().push(user);
        let first = self.first.lock().unwrap().pop_front();
        let answer = first.unwrap_or(*self.answer.lock().unwrap());
        Box::pin(async move { answer })
    }
}

/// A Hub with the switch on that asks `Asks`.
async fn hub() -> (Hub, Arc<Asks>) {
    let hub = Hub::with_types(with_switch(true), types()).await;
    let asks = Asks::new();
    hub.deployer.set_may_deploy_binary(asks.clone());
    (hub, asks)
}

/// A static program; each `tail` makes another one.
fn elf(tail: &str) -> Vec<u8> {
    let mut program = craft(&Craft::x86_64_exec());
    program.extend_from_slice(tail.as_bytes());
    program
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn packed(files: &[(&str, &[u8])]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (path, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, *bytes).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// The project file of a space of `content_type`, with a program or not.
fn project_of(name: &str, content_type: &str, binary: bool) -> String {
    let runtime = if binary {
        "\n[runtime]\nbinary = \"dist/hello\"\n"
    } else {
        ""
    };
    format!(
        "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"{content_type}\"\n{runtime}"
    )
}

/// Uploads a bundle with `program` at `dist/hello`.
async fn bundle(
    hub: &Hub,
    (space, name, content_type): (SpaceId, &str, &str),
    binary: bool,
    program: &[u8],
) -> BundleId {
    let project = project_of(name, content_type, binary);
    let main = format!("{MAIN_RS}\n// {}\n", sha256(program));
    let files: Vec<(&str, &[u8])> = vec![
        ("openseat.toml", project.as_bytes()),
        ("Cargo.toml", CARGO_TOML.as_bytes()),
        ("Cargo.lock", CARGO_LOCK.as_bytes()),
        ("src/main.rs", main.as_bytes()),
        ("dist/hello", program),
        ("dist/other", program),
    ];
    hub.deployer
        .bundles()
        .store_archive(space, &packed(&files), hub.now())
        .await
        .unwrap()
        .bundle
        .id
}

async fn new_space(hub: &Hub, name: &str, content_type: &str) -> SpaceId {
    hub.deployer
        .ensure_space(&name.parse().unwrap(), content_type, None, None, hub.user)
        .await
        .unwrap()
        .0
        .id
}

async fn deploy_as(hub: &Hub, space: SpaceId, bundle: BundleId, user: UserId) -> Deployment {
    let begun = hub
        .deployer
        .create_deployment_from(space, bundle, user, false, None, by_a_person())
        .await
        .unwrap();
    hub.finish(begun.id).await
}

fn by_a_person() -> Asked {
    Asked {
        client: Some(CLIENT.parse().unwrap()),
        ..Asked::by_the_hub()
    }
}

/// The space `sales` of the type `rust` with two versions, `one` and `two`:
/// uploaded programs, or built ones.
async fn two_versions(hub: &Hub, binary: bool) -> SpaceId {
    let space = new_space(hub, "sales", "rust").await;
    for tail in ["one", "two"] {
        let bundle = bundle(hub, (space, "sales", "rust"), binary, &elf(tail)).await;
        let ended = deploy_as(hub, space, bundle, hub.user).await;
        assert_eq!(
            ended.state,
            DeploymentState::Succeeded,
            "{:?}",
            hub.deployer.deployment_error(&ended)
        );
    }
    space
}

/// The turn of `name` in a rebuild by `by`.
async fn rebuild(hub: &Hub, by: UserId, name: &str, to: Option<&str>) -> RebuildSpace {
    rebuild_with(hub, by, name, to, true).await
}

async fn rebuild_with(
    hub: &Hub,
    by: UserId,
    name: &str,
    to: Option<&str>,
    binaries: bool,
) -> RebuildSpace {
    let request = RebuildRequest {
        spaces: vec![name.parse().unwrap()],
        to_backend: to.map(str::to_owned),
        ..RebuildRequest::default()
    };
    let started = hub
        .deployer
        .start_rebuild(by, request, &|_| true, &|_| true, &|_| binaries)
        .await
        .unwrap();
    for _ in 0..4000 {
        let now = hub.deployer.rebuild(started.id).await.unwrap().unwrap();
        let over = |s: &RebuildSpace| {
            !matches!(
                s.state,
                RebuildSpaceState::Waiting | RebuildSpaceState::Deploying
            )
        };
        if now.state != RebuildState::Running && now.spaces.iter().all(over) {
            return now.spaces[0].clone();
        }
        hub.breathe().await;
    }
    panic!("the rebuild did not end");
}

async fn roll_back(hub: &Hub, space: SpaceId, asked: Asked) -> Result<Change> {
    hub.deployer
        .activate_version(space, hub.user, 1, false, asked)
        .await
}

/// A Git service whose branch points at a bundle that is there already.
#[derive(Default)]
struct Pushed(Mutex<Option<(String, BundleId)>>);

impl SourcePoller for Pushed {
    fn head<'a>(
        &'a self,
        _source: &'a FollowedSource,
    ) -> PortFuture<'a, std::result::Result<String, PollError>> {
        let commit = self.0.lock().unwrap().as_ref().unwrap().0.clone();
        Box::pin(async move { Ok(commit) })
    }

    fn fetch<'a>(
        &'a self,
        _source: &'a FollowedSource,
        _commit: &'a str,
    ) -> PortFuture<'a, Result<FetchedBundle>> {
        let bundle = self.0.lock().unwrap().as_ref().unwrap().1;
        Box::pin(async move {
            Ok(FetchedBundle {
                bundle,
                existing: true,
            })
        })
    }
}

struct MayFollow;

impl FollowGuard for MayFollow {
    fn owner_can_deploy<'a>(
        &'a self,
        _source: &'a FollowedSource,
        _now: i64,
    ) -> PortFuture<'a, Result<Option<FollowStop>>> {
        Box::pin(async { Ok(None) })
    }
}

/// The space follows a branch, set by `by`; each [`push`] deploys.
async fn follow(hub: &Hub, space: SpaceId, by: UserId) -> Arc<Pushed> {
    let git = Arc::new(Pushed::default());
    hub.deployer.set_follow(FollowParts {
        poller: git.clone(),
        guard: Arc::new(MayFollow),
        interval: INTERVAL,
    });
    let github = Integration {
        id: IntegrationId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        name: "github".into(),
        display_name: "GitHub".into(),
        template: Template::Github,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: None,
        client_id: "id".into(),
        client_secret_key_id: "k".into(),
        client_secret_ciphertext: vec![1],
        scopes: vec!["repo".into()],
    };
    hub.store.insert_integration(&github).await.unwrap();
    hub.store
        .put_source(&Source {
            space_id: space,
            created_at: hub.now(),
            updated_at: hub.now(),
            revision: 1,
            integration_id: github.id,
            repository: "acme/sales".into(),
            git_ref: "main".into(),
            path: ".".into(),
            set_by: by,
            set_at: hub.now(),
            follow: true,
            tried_commit: None,
            tries: 0,
            tried_given_up: false,
            stopped_reason: None,
            poll_requested_at: None,
            early_polled_at: None,
        })
        .await
        .unwrap();
    // The first look only learns the source.
    hub.deployer.tick_follow().await.unwrap();
    git
}

/// Pushes `bundle` as `commit`, and waits for the deployment it makes.
async fn push(hub: &Hub, git: &Pushed, commit: &str, bundle: BundleId) -> Deployment {
    *git.0.lock().unwrap() = Some((commit.to_owned(), bundle));
    hub.clock.advance(INTERVAL);
    let looked = hub.deployer.tick_follow().await.unwrap();
    let mut deployed = looked.deployed;
    deployed.extend(hub.deployer.follow_work_done().await.deployed);
    assert_eq!(deployed.len(), 1, "one push, one deployment");
    hub.finish(deployed[0]).await
}

fn assert_not_allowed(e: &Error, says: &str) {
    assert_eq!(e.code, ErrorCode::BinaryNotAllowed, "{e}");
    assert!(e.message.contains(says), "no `{says}` in: {}", e.message);
}

/// The error a deployment ended with.
fn error_of(hub: &Hub, ended: &Deployment) -> Error {
    let body = hub.deployer.deployment_error(ended).expect("it failed");
    Error::new(body.code, body.message)
}

/// What the Hub wrote into the plan of the space's active version.
async fn checked_of(hub: &Hub, space: SpaceId) -> CheckedBinary {
    let version = hub.active_version(space).await;
    match version.plan.environment() {
        Some(EnvironmentPlan::PrebuiltBinary {
            checked: Some(checked),
            ..
        }) => checked.clone(),
        other => panic!("not a checked program: {other:?}"),
    }
}

/// The bundle's copy of the program, for a test that changes it. Nothing of
/// an unpacked bundle is writable, so its directory and the file are made so:
/// only root could change them without.
fn file_to_change(hub: &Hub, space: SpaceId, bundle: BundleId) -> PathBuf {
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::PermissionsExt;
    let file = hub.layout.bundle(space, bundle).join("dist/hello");
    set_permissions(file.parent().unwrap(), Permissions::from_mode(0o755)).unwrap();
    set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
    file
}

/// A program is checked, copied and recorded; the log says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uploaded_program_is_checked_copied_and_put_into_service() {
    let (hub, asks) = hub().await;
    for (name, content_type, binary) in [("sales", "rust", true), ("tool", "mine", false)] {
        let space = new_space(&hub, name, content_type).await;
        let program = elf(name);
        let bundle = bundle(&hub, (space, name, content_type), binary, &program).await;
        let ended = deploy_as(&hub, space, bundle, hub.user).await;
        assert_eq!(ended.error_code, None, "{name}");
        assert!(asks.asked().contains(&hub.user));
        let version = hub.active_version(space).await;
        assert_eq!(
            checked_of(&hub, space).await,
            CheckedBinary {
                sha256: sha256(&program),
                size: program.len() as u64,
                arch: "x86_64".into(),
                linking: "static".into(),
                glibc: None,
            }
        );
        let ready = hub.instances(space, InstanceState::Ready);
        let copy = hub.spec_of(&ready[0]).env_path.join("bin/hello");
        assert_eq!(std::fs::read(copy).unwrap(), program, "{name}");
        hub.assert_serving(space, &version).await;
        let log = hub.log_lines(ended.id).join("\n");
        assert!(
            log.contains("this program was not built by the Hub"),
            "{log}"
        );
        assert!(log.contains(&sha256(&program)), "{log}");
        assert!(log.contains(" with the uploaded program `hello`"), "{log}");
        // The node reports nothing it lacks, and a Hub that starts now
        // starts the program again.
        hub.deployer.converge(space).await;
        assert!(hub.deployer.unavailable_versions().is_empty());
        assert!(hub.deployer.wanted_spec(space).await.unwrap().is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_switch_off_refuses_everyone_at_the_request() {
    let hub = Hub::with_types(with_switch(false), types()).await;
    let asks = Asks::new();
    hub.deployer.set_may_deploy_binary(asks.clone());
    let admin = hub.administrator("adm").await;
    let space = new_space(&hub, "sales", "rust").await;
    let bundle = bundle(&hub, (space, "sales", "rust"), true, &elf("")).await;
    let before = hub.events.all().len();
    for user in [hub.user, admin] {
        let refused = hub
            .deployer
            .create_deployment_from(space, bundle, user, false, None, by_a_person())
            .await
            .unwrap_err();
        assert_not_allowed(&refused, "rust.allow_binary");
        assert_eq!(refused.code.http_status(), Some(403));
    }
    assert!(asks.asked().is_empty(), "the switch comes first");
    let rows = hub.store.list_deployments(space, None, 10).await.unwrap();
    assert!(rows.is_empty(), "{rows:?}");
    // One refusal for each account, and nothing else.
    let events = hub.events.all().split_off(before);
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events.iter().all(|e| e.kind == "binary.refused"
        && e.reason == Some(ErrorCode::BinaryNotAllowed)
        && e.space_id == Some(space)
        && e.source_addr == Some(CLIENT.parse::<IpAddr>().unwrap())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_road_to_service_asks_the_account() {
    let lacks = "`space.deploy_binary`";
    let (hub, asks) = hub().await;
    let admin = hub.administrator("adm").await;
    let space = two_versions(&hub, true).await;
    let mine = new_space(&hub, "tool", "mine").await;
    let first = bundle(&hub, (mine, "tool", "mine"), false, &elf("one")).await;
    assert_eq!(
        deploy_as(&hub, mine, first, hub.user).await.error_code,
        None
    );
    let third = bundle(&hub, (space, "sales", "rust"), true, &elf("three")).await;
    let second_mine = bundle(&hub, (mine, "tool", "mine"), false, &elf("two")).await;
    let serving = hub.active_version(space).await;
    let serving_mine = hub.active_version(mine).await;
    let starts = hub.starts();

    asks.say(Some(BinaryMay::NoDeployBinary));
    // A deployment.
    let refused = hub
        .deployer
        .create_deployment(space, third, hub.user, false)
        .await
        .unwrap_err();
    assert_not_allowed(&refused, lacks);
    assert_eq!(asks.asked(), [hub.user]);
    // A rollback.
    let refused = roll_back(&hub, space, by_a_person()).await.unwrap_err();
    assert_not_allowed(&refused, lacks);
    // A rebuild.
    let row = rebuild(&hub, admin, "sales", None).await;
    assert_eq!(row.state, RebuildSpaceState::Skipped);
    assert!(row.reason.as_deref().unwrap().contains(lacks), "{row:?}");
    // An operator's type, whose project file names no program.
    let ended = deploy_as(&hub, mine, second_mine, hub.user).await;
    assert_not_allowed(&error_of(&hub, &ended), lacks);
    // A followed push.
    let git = follow(&hub, space, hub.user).await;
    let ended = push(&hub, &git, "c3", third).await;
    assert_not_allowed(&error_of(&hub, &ended), lacks);

    assert_eq!(hub.starts(), starts, "nothing was started");
    hub.assert_serving(space, &serving).await;
    hub.assert_serving(mine, &serving_mine).await;

    // `space.deploy` is asked with it.
    asks.say(Some(BinaryMay::NoDeploy));
    let refused = roll_back(&hub, space, by_a_person()).await.unwrap_err();
    assert_not_allowed(&refused, "`space.deploy`");
}

/// The same roads with a program that the Hub builds: nobody is asked, and
/// the switch says nothing about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_is_built_asks_nobody() {
    let hub = Hub::with_types(with_switch(false), types()).await;
    let asks = Asks::new();
    hub.deployer.set_may_deploy_binary(asks.clone());
    asks.say(None);
    let admin = hub.administrator("adm").await;
    let space = two_versions(&hub, false).await;
    let change = roll_back(&hub, space, by_a_person()).await.unwrap();
    hub.succeeded(&change).await;
    let row = rebuild(&hub, admin, "sales", None).await;
    assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
    let git = follow(&hub, space, hub.user).await;
    let next = bundle(&hub, (space, "sales", "rust"), false, &elf("three")).await;
    assert_eq!(push(&hub, &git, "c3", next).await.error_code, None);
    let mine = new_space(&hub, "tool", "mine-built").await;
    let own = bundle(&hub, (mine, "tool", "mine-built"), false, &elf("")).await;
    let ended = deploy_as(&hub, mine, own, hub.user).await;
    assert_eq!(ended.error_code, None);
    assert!(asks.asked().is_empty());
    assert!(hub.events.kinds("binary.").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_without_the_entry_is_refused_though_its_account_may() {
    let (hub, asks) = hub().await;
    let admin = hub.administrator("adm").await;
    let space = two_versions(&hub, true).await;
    asks.say(Some(BinaryMay::Yes));
    let narrow = Asked {
        deploys_binary: false,
        ..by_a_person()
    };
    let third = bundle(&hub, (space, "sales", "rust"), true, &elf("three")).await;
    let refused = hub
        .deployer
        .create_deployment_from(space, third, hub.user, false, None, narrow)
        .await
        .unwrap_err();
    assert_not_allowed(&refused, "token");
    let refused = roll_back(&hub, space, narrow).await.unwrap_err();
    assert_not_allowed(&refused, "token");
    let row = rebuild_with(&hub, admin, "sales", None, false).await;
    assert_eq!(row.state, RebuildSpaceState::Skipped);
    let reason = row.reason.unwrap();
    assert!(reason.contains("token") && reason != NO_DEPLOY_HERE);
    // The plan of an operator's type, which no request could name.
    let mine = new_space(&hub, "tool", "mine").await;
    let own = bundle(&hub, (mine, "tool", "mine"), false, &elf("")).await;
    let begun = hub
        .deployer
        .create_deployment_from(mine, own, hub.user, false, None, narrow)
        .await
        .unwrap();
    let ended = hub.finish(begun.id).await;
    assert_not_allowed(&error_of(&hub, &ended), "token");
    assert!(asks.asked().is_empty(), "the credential comes first");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_asks_its_starter_and_not_the_owner() {
    let (hub, asks) = hub().await;
    let admin = hub.administrator("adm").await;
    let space = two_versions(&hub, true).await;
    let before = checked_of(&hub, space).await;
    asks.say(Some(BinaryMay::Yes));
    let row = rebuild(&hub, admin, "sales", None).await;
    assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
    let asked = asks.asked();
    // At the start, at the space's turn, and in the plan.
    assert!(asked.len() >= 3, "{asked:?}");
    assert!(asked.iter().all(|user| *user == admin), "{asked:?}");
    assert_eq!(checked_of(&hub, space).await, before);
    // Its deployment has no client address (D4).
    let event = hub.events.last("binary.deployed").unwrap();
    assert_eq!((event.actor_id, event.source_addr), (Some(admin), None));

    // Lost between the turn and the plan: the plan refuses.
    asks.say(Some(BinaryMay::NoDeployBinary));
    let yes = Some(BinaryMay::Yes);
    asks.first.lock().unwrap().extend([yes, yes]);
    let serving = hub.active_version(space).await;
    let row = rebuild(&hub, admin, "sales", None).await;
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    let ended = hub.deployment(row.deployment_id.unwrap()).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotAllowed));
    hub.assert_serving(space, &serving).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_cannot_be_had_refuses() {
    // No check set at all.
    let unset = Hub::with_types(with_switch(true), types()).await;
    // A check that cannot answer.
    let (silent, asks) = hub().await;
    asks.say(None);
    for hub in [&unset, &silent] {
        // The file is not even there: an open would say so.
        let space = new_space(hub, "sales", "rust").await;
        let bundle_id = bundle(hub, (space, "sales", "rust"), true, &elf("")).await;
        std::fs::remove_file(file_to_change(hub, space, bundle_id)).unwrap();
        let refused = hub
            .deployer
            .create_deployment(space, bundle_id, hub.user, false)
            .await
            .unwrap_err();
        assert_not_allowed(&refused, "could not find out");
        let mine = new_space(hub, "tool", "mine").await;
        let own = bundle(hub, (mine, "tool", "mine"), false, &elf("")).await;
        // Of an operator's type the plan itself looks for the file in the
        // bundle's list. It is there, and no program: an open would say so.
        std::fs::write(file_to_change(hub, mine, own), "no program").unwrap();
        let ended = deploy_as(hub, mine, own, hub.user).await;
        assert_not_allowed(&error_of(hub, &ended), "could not find out");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_right_lost_while_a_rollback_waits_stops_it() {
    let (hub, asks) = hub().await;
    let space = two_versions(&hub, true).await;
    let serving = hub.active_version(space).await;
    let starts = hub.starts();
    asks.say(Some(BinaryMay::NoDeployBinary));
    asks.first.lock().unwrap().push_back(Some(BinaryMay::Yes));
    let change = roll_back(&hub, space, by_a_person()).await.unwrap();
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotAllowed));
    assert_eq!(asks.asked(), [hub.user, hub.user]);
    assert_eq!(hub.starts(), starts);
    hub.assert_serving(space, &serving).await;
}

/// The same for a job, whose rollback is applied by another path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_with_an_uploaded_program_runs_and_its_rollback_asks_twice() {
    let (hub, asks) = hub().await;
    hub.deployer.start_runner();
    let space = new_space(&hub, "nightly", "script-rust").await;
    for tail in ["one", "two"] {
        let bundle = bundle(&hub, (space, "nightly", "script-rust"), true, &elf(tail)).await;
        let ended = deploy_as(&hub, space, bundle, hub.user).await;
        assert_eq!(ended.error_code, None);
    }
    let run = hub
        .deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap();
    let ended = hub.run_ended(run.id).await;
    assert_eq!(ended.reason, None, "{ended:?}");
    let serving = hub.active_version(space).await;
    asks.say(Some(BinaryMay::NoDeployBinary));
    asks.first.lock().unwrap().push_back(Some(BinaryMay::Yes));
    let change = roll_back(&hub, space, by_a_person()).await.unwrap();
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotAllowed));
    assert_eq!(hub.active_version(space).await.id, serving.id);
    asks.say(Some(BinaryMay::Yes));
    let change = roll_back(&hub, space, by_a_person()).await.unwrap();
    hub.succeeded(&change).await;
    let event = hub.events.last("binary.activated").unwrap();
    assert_eq!(event.detail["sha256"], sha256(&elf("one")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_without_the_right_learns_nothing_of_the_file() {
    let (hub, asks) = hub().await;
    let script = b"#!/bin/sh\necho hi\n";
    let space = new_space(&hub, "sales", "rust").await;
    let named = bundle(&hub, (space, "sales", "rust"), true, script).await;
    let mine = new_space(&hub, "tool", "mine").await;
    let own = bundle(&hub, (mine, "tool", "mine"), false, script).await;
    let git = follow(&hub, space, hub.user).await;
    asks.say(Some(BinaryMay::NoDeployBinary));
    let refused = hub
        .deployer
        .create_deployment(space, named, hub.user, false)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BinaryNotAllowed);
    let ended = deploy_as(&hub, mine, own, hub.user).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotAllowed));
    // By following, also where the bundle does not have the file at all.
    std::fs::remove_file(file_to_change(&hub, space, named)).unwrap();
    let ended = push(&hub, &git, "c1", named).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotAllowed));
    // Whoever may is told what the file is, and the event log has the code.
    asks.say(Some(BinaryMay::Yes));
    hub.clock.advance(Duration::from_secs(61));
    let ended = deploy_as(&hub, mine, own, hub.user).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotElf));
    let event = hub.events.last("binary.refused").unwrap();
    assert_eq!(event.reason, Some(ErrorCode::BinaryNotElf));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn following_goes_on_after_a_refused_push() {
    let (hub, asks) = hub().await;
    asks.say(Some(BinaryMay::NoDeployBinary));
    let mgr = hub.user("mgr").await;
    let space = new_space(&hub, "sales", "rust").await;
    let git = follow(&hub, space, mgr).await;
    let with = bundle(&hub, (space, "sales", "rust"), true, &elf("")).await;
    let ended = push(&hub, &git, "c1", with).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotAllowed));
    assert_eq!(asks.asked(), [mgr], "who set the source");
    let without = bundle(&hub, (space, "sales", "rust"), false, &elf("")).await;
    let ended = push(&hub, &git, "c2", without).await;
    assert_eq!(ended.error_code, None);
    let source = hub.store.source(space).await.unwrap().unwrap();
    assert!(source.follow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_the_switch_off_stops_nothing_that_runs() {
    let (first, _) = hub().await;
    let admin = first.administrator("adm").await;
    let space = two_versions(&first, true).await;
    first
        .deployer
        .add_alias(space, first.user, &"shop".parse().unwrap())
        .await
        .unwrap();
    // The operator turns it off and restarts the Hub.
    let hub = Hub::on(first.host.clone(), with_switch(false));
    drop(first);
    let asks = Asks::new();
    hub.deployer.set_may_deploy_binary(asks.clone());
    hub.deployer.recover().await.unwrap();
    let specs = hub.deployer.wanted_specs().await.unwrap();
    assert!(specs.failed.is_empty(), "{:?}", specs.failed);
    assert_eq!(specs.wanted.len(), 1);
    hub.dispatcher.adopt(specs.wanted).await.unwrap();

    let restart = hub.deployer.restart(space, hub.user).await.unwrap();
    hub.succeeded(&restart).await;
    let mut settings = hub.reload(space).await.settings;
    settings.launch.env.insert("GREETING".into(), "hi".into());
    let outcome = hub
        .deployer
        .change_settings(space, hub.user, settings, None, false)
        .await
        .unwrap();
    let SettingsOutcome::Change(change) = outcome else {
        panic!("a variable replaces the instances")
    };
    hub.succeeded(&change).await;
    for force in [false, true] {
        let secret = hub
            .deployer
            .set_secret(space, hub.user, "KEY", "value", force)
            .await
            .unwrap();
        hub.succeeded(&secret).await;
    }
    let primary = hub
        .deployer
        .set_primary_address(space, hub.user, "shop")
        .await
        .unwrap();
    hub.succeeded(&primary).await;
    let serving = hub.active_version(space).await;
    hub.assert_serving(space, &serving).await;
    assert!(hub.events.kinds("binary.").is_empty());

    let switch = "rust.allow_binary";
    let third = bundle(&hub, (space, "sales", "rust"), true, &elf("three")).await;
    let refused = hub
        .deployer
        .create_deployment(space, third, hub.user, false)
        .await
        .unwrap_err();
    assert_not_allowed(&refused, switch);
    let refused = roll_back(&hub, space, by_a_person()).await.unwrap_err();
    assert_not_allowed(&refused, switch);
    let row = rebuild(&hub, admin, "sales", None).await;
    assert_eq!(row.state, RebuildSpaceState::Skipped);
    assert!(row.reason.as_deref().unwrap().contains(switch), "{row:?}");
    assert!(asks.asked().is_empty());
    hub.assert_serving(space, &serving).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_events_say_what_was_deployed_and_by_whom() {
    let (hub, asks) = hub().await;
    let mgr = hub.user("mgr").await;
    let space = two_versions(&hub, true).await;
    assert_eq!(hub.events.kinds("binary."), ["binary.deployed"; 2]);
    let client = Some(CLIENT.parse::<IpAddr>().unwrap());
    let detail = |number: u32, program: &[u8]| {
        serde_json::json!({
            "version": number,
            "sha256": sha256(program),
            "size": program.len(),
            "arch": "x86_64",
            "linking": "static",
            "glibc": null,
        })
    };
    let deployed = hub.events.last("binary.deployed").unwrap();
    assert_eq!(deployed.detail, detail(2, &elf("two")));
    assert_eq!(deployed.space_id, Some(space));
    assert_eq!(deployed.actor_id, Some(hub.user));
    assert_eq!(deployed.source_addr, client);
    let change = roll_back(&hub, space, by_a_person()).await.unwrap();
    hub.succeeded(&change).await;
    let activated = hub.events.last("binary.activated").unwrap();
    assert_eq!(activated.detail, detail(1, &elf("one")));
    assert_eq!(activated.actor_id, Some(hub.user));
    assert_eq!(activated.source_addr, client);

    asks.say(Some(BinaryMay::NoDeployBinary));
    let third = bundle(&hub, (space, "sales", "rust"), true, &elf("three")).await;
    let refuse = async |user: UserId| {
        hub.deployer
            .create_deployment(space, third, user, false)
            .await
            .unwrap_err();
    };
    for _ in 0..5 {
        refuse(hub.user).await;
    }
    refuse(mgr).await;
    let refusals = || {
        let all = hub.events.all().into_iter();
        all.filter(|e| e.kind == "binary.refused")
            .map(|e| e.actor_id.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(refusals(), [hub.user, mgr]);
    hub.clock.advance(Duration::from_secs(60));
    refuse(hub.user).await;
    assert_eq!(refusals(), [hub.user, mgr, hub.user]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_member_refuses_the_kind() {
    let (hub, _) = hub().await;
    let space = two_versions(&hub, true).await;
    let third = bundle(&hub, (space, "sales", "rust"), true, &elf("three")).await;
    let older = PREBUILT_KINDS_SERIAL.checked_sub(1).unwrap();
    join_member_of_serial(&hub.store.inner, "old-1", "old", false, older).await;
    let ended = deploy_as(&hub, space, third, hub.user).await;
    let refused = error_of(&hub, &ended);
    assert_eq!(refused.code, ErrorCode::PlanClusterMixed, "{refused}");
    assert!(
        refused
            .message
            .contains("node `old` runs a release that does not know uploaded programs"),
        "{refused}"
    );
    let refused = roll_back(&hub, space, by_a_person()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::PlanClusterMixed, "{refused}");
    // The member leaves: both go ahead.
    hub.store
        .leave_member(&NodeId("old-1".to_owned()), false)
        .await
        .unwrap();
    assert_eq!(
        deploy_as(&hub, space, third, hub.user).await.error_code,
        None
    );
    let change = roll_back(&hub, space, by_a_person()).await.unwrap();
    hub.succeeded(&change).await;
}

/// The event log names the file that runs, so a definition cannot bring one
/// program and start another (the design lead's decision for P6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_that_starts_another_file_than_its_program_is_refused() {
    let (hub, _) = hub().await;
    for content_type in ["other-file", "other-name", "job-other"] {
        let space = new_space(&hub, content_type, content_type).await;
        let own = bundle(&hub, (space, content_type, content_type), false, &elf("")).await;
        let ended = deploy_as(&hub, space, own, hub.user).await;
        let refused = error_of(&hub, &ended);
        assert_eq!(refused.code, ErrorCode::PlanScriptError, "{refused}");
        assert!(refused.message.contains("`{env}/bin/hello`"), "{refused}");
        assert!(hub.store.list_versions(space).await.unwrap().is_empty());
    }
    assert_eq!(hub.starts(), 0);
}

/// A link is not followed when the program is checked, nor when it is
/// copied; and a file that is not the one that was checked is not copied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_or_a_file_changed_after_its_check_is_refused() {
    let (hub, _) = hub().await;
    let space = new_space(&hub, "sales", "rust").await;
    let relink = |file: &PathBuf| {
        std::fs::remove_file(file).unwrap();
        std::os::unix::fs::symlink("other", file).unwrap();
    };
    // `dist/other` is the same program, so only the link is wrong.
    let linked = bundle(&hub, (space, "sales", "rust"), true, &elf("linked")).await;
    relink(&file_to_change(&hub, space, linked));
    // The type does not find it in the bundle's list, which has no links.
    let ended = deploy_as(&hub, space, linked, hub.user).await;
    assert_eq!(ended.error_code, Some(ErrorCode::PlanInvalidProjectFile));

    for what in ["link", "file"] {
        let swapped = bundle(&hub, (space, "sales", "rust"), true, &elf(what)).await;
        hub.backend.hold_prepare(true);
        let begun = hub
            .deployer
            .create_deployment(space, swapped, hub.user, false)
            .await
            .unwrap();
        let builds = hub.backend.prepares_begun();
        hub.until("the copy to be asked for", || async {
            hub.backend.prepares_begun() > builds
        })
        .await;
        let file = file_to_change(&hub, space, swapped);
        if what == "link" {
            relink(&file);
        } else {
            std::fs::write(file, elf("another program")).unwrap();
        }
        // More than a minute after the last refusal: this one is recorded.
        hub.clock.advance(Duration::from_secs(61));
        let refusals = hub.events.kinds("binary.refused").len();
        hub.backend.hold_prepare(false);
        let ended = hub.finish(begun.id).await;
        let refused = error_of(&hub, &ended);
        assert_eq!(refused.code, ErrorCode::RequestInvalid, "{what}: {refused}");
        assert!(refused.message.contains("changed"), "{what}: {refused}");
        assert_eq!(hub.events.kinds("binary.refused").len(), refusals + 1);
        let event = hub.events.last("binary.refused").unwrap();
        assert_eq!(event.reason, Some(ErrorCode::RequestInvalid));
        assert_eq!(event.actor_id, Some(hub.user));
    }
    assert!(hub.store.list_versions(space).await.unwrap().is_empty());
    assert!(hub.events.kinds("binary.deployed").is_empty());
    assert_eq!(hub.starts(), 0, "nothing was started");
}

/// The largest program is the operator's to say.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_over_the_operators_limit_is_refused() {
    let mut config = with_switch(true);
    config.rust.binary_max_size = openseat_types::units::ByteSize::from_mib(1);
    let hub = Hub::with_types(config, types()).await;
    hub.deployer.set_may_deploy_binary(allow_binaries());
    let space = new_space(&hub, "sales", "rust").await;
    let mut program = elf("");
    program.resize((1 << 20) + 1, 7);
    let bundle = bundle(&hub, (space, "sales", "rust"), true, &program).await;
    let ended = deploy_as(&hub, space, bundle, hub.user).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryTooLarge));
}

/// A move checks the program again, for the backend it goes to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_asks_and_checks_for_its_target() {
    let (hub, b) = Hub::with_backends_a_and_b_and(with_switch(true)).await;
    hub.fake.share_moving_with(&b.fake);
    let asks = Asks::new();
    hub.deployer.set_may_deploy_binary(asks.clone());
    let admin = hub.administrator("adm").await;
    let space = two_versions(&hub, true).await;
    asks.say(Some(BinaryMay::NoDeployBinary));
    let row = rebuild(&hub, admin, "sales", Some("b")).await;
    assert_eq!(row.state, RebuildSpaceState::Skipped, "{row:?}");
    assert_eq!(hub.reload(space).await.backend.as_deref(), Some("a"));
    asks.say(Some(BinaryMay::Yes));
    let copies = b.prepares_begun();
    let row = rebuild(&hub, admin, "sales", Some("b")).await;
    assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
    assert_eq!(b.prepares_begun(), copies + 1);
    assert_eq!(hub.reload(space).await.backend.as_deref(), Some("b"));
    assert_eq!(checked_of(&hub, space).await.sha256, sha256(&elf("two")));
}

/// Takes what the Hub found out of the stored plan of the active version,
/// as a database written by something else would have it.
async fn forget_the_check(hub: &Hub, space: SpaceId) {
    let version = hub.active_version(space).await;
    let statement = match &*hub.host.at {
        StoreAt::Sqlite(_) => format!(
            "UPDATE versions SET plan = json_remove(plan, '$.environment.checked') \
             WHERE id = '{}'",
            version.id
        ),
        StoreAt::Postgres(_) => format!(
            "UPDATE versions SET plan = (plan::jsonb #- '{{environment,checked}}')::text \
             WHERE id = '{}'",
            version.id
        ),
    };
    hub.on_the_database(&statement).await;
}

/// A version whose program nothing checked is not started for a change
/// either: nothing is stored, but for a change that is forced, which says
/// that what runs keeps the old value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_a_version_that_no_hub_checked_starts_nothing() {
    use openseat_store::repo::AccessRepo;
    let (hub, _) = hub().await;
    let space = two_versions(&hub, true).await;
    hub.deployer
        .add_alias(space, hub.user, &"shop".parse().unwrap())
        .await
        .unwrap();
    forget_the_check(&hub, space).await;
    let starts = hub.starts();
    let before = hub.reload(space).await;
    let mut settings = before.settings.clone();
    settings.launch.env.insert("GREETING".into(), "hi".into());
    let refused = hub
        .deployer
        .change_settings(space, hub.user, settings, None, false)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::PlanToolUnavailable, "{refused}");
    let failed = async |change: Change| {
        let ended = hub.finish_change(&change).await;
        assert_eq!(ended.error_code, Some(ErrorCode::PlanToolUnavailable));
        hub.deployer.change_error(&ended).unwrap().message
    };
    let primary = hub.deployer.set_primary_address(space, hub.user, "shop");
    failed(primary.await.unwrap()).await;
    let secret = hub.deployer.set_secret(space, hub.user, "KEY", "v", false);
    failed(secret.await.unwrap()).await;
    assert_eq!(hub.reload(space).await.settings, before.settings);
    assert!(hub.store.secret(space, "KEY").await.unwrap().is_none());
    let secret = hub.deployer.set_secret(space, hub.user, "KEY", "v", true);
    let message = failed(secret.await.unwrap()).await;
    assert!(
        message.contains("is stored, but the space could not be given it")
            && message.contains("new ones may start, with the old values"),
        "{message}"
    );
    assert!(hub.store.secret(space, "KEY").await.unwrap().is_some());
    assert_eq!(hub.starts(), starts, "nothing was started");
}

/// A job whose environment's row alone says that its program was uploaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_whose_environment_alone_says_it_was_uploaded_is_not_run() {
    let (hub, _) = hub().await;
    let space = new_space(&hub, "nightly", "script-rust").await;
    let built = bundle(&hub, (space, "nightly", "script-rust"), false, &elf("")).await;
    let ended = deploy_as(&hub, space, built, hub.user).await;
    assert_eq!(ended.error_code, None);
    let version = hub.active_version(space).await;
    openseat_store::testing_roles::write_environment_kind(
        &hub.store.inner,
        version.environment_id.unwrap(),
        EnvironmentKind::PrebuiltBinary.as_str(),
    )
    .await
    .unwrap();
    let refused = hub.deployer.request_run(space, Some(hub.user)).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::PlanToolUnavailable);
    let runs = hub.store.list_runs(space, None, 10).await.unwrap();
    assert!(runs.is_empty(), "{runs:?}");
}

/// `[launch] command` of a project file.
fn launch(command: &[&str]) -> String {
    format!("\n[launch]\ncommand = {}\n", serde_json::json!(command))
}

/// Uploads a program with this text at the end of its project file.
async fn bundle_with(hub: &Hub, space: SpaceId, binary: bool, more: &str) -> BundleId {
    let project = project_of("sales", "rust", binary) + more;
    let program = elf(more);
    let main = format!("{MAIN_RS}\n// {}\n", sha256(&program));
    let files: Vec<(&str, &[u8])> = vec![
        ("openseat.toml", project.as_bytes()),
        ("Cargo.toml", CARGO_TOML.as_bytes()),
        ("Cargo.lock", CARGO_LOCK.as_bytes()),
        ("src/main.rs", main.as_bytes()),
        ("dist/hello", &program),
        ("dist/other", &program),
    ];
    hub.deployer
        .bundles()
        .store_archive(space, &packed(&files), hub.now())
        .await
        .unwrap()
        .bundle
        .id
}

/// The commands that replace the plan's and start something else.
const OTHERS: [&[&str]; 4] = [
    &["{bundle}/dist/other"],
    &["{bundle}/dist/hello"],
    &["{env}/bin/../bin/hello"],
    &["/usr/bin/env", "{env}/bin/hello"],
];

/// The space's own command replaces the plan's: it too must start the file
/// that was checked, and may only add arguments.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_command_of_the_project_starts_the_program_or_is_refused() {
    let (hub, _) = hub().await;
    let space = new_space(&hub, "sales", "rust").await;
    for other in OTHERS {
        let own = bundle_with(&hub, space, true, &launch(other)).await;
        let ended = deploy_as(&hub, space, own, hub.user).await;
        let refused = error_of(&hub, &ended);
        let code = ErrorCode::PlanInvalidProjectFile;
        assert_eq!(refused.code, code, "{other:?}: {refused}");
        assert!(refused.message.contains("`{env}/bin/hello`"), "{refused}");
    }
    assert_eq!(hub.backend.prepares_begun(), 0, "nothing was copied");
    assert_eq!(hub.starts(), 0);
    let more = launch(&["{env}/bin/hello", "--listen", "{socket}"]);
    let own = bundle_with(&hub, space, true, &more).await;
    assert_eq!(deploy_as(&hub, space, own, hub.user).await.error_code, None);
    let ready = hub.instances(space, InstanceState::Ready);
    let spec = hub.spec_of(&ready[0]);
    let program = spec.env_path.join("bin/hello");
    assert_eq!(spec.command[0], program.to_str().unwrap());
    assert_eq!(spec.command[1], "--listen");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_change_may_not_start_another_file() {
    let (hub, _) = hub().await;
    let space = two_versions(&hub, true).await;
    let before = hub.reload(space).await;
    let starts = hub.starts();
    let with = |command: &[&str]| {
        let mut settings = before.settings.clone();
        settings.launch.command = Some(command.iter().map(|c| (*c).to_owned()).collect());
        hub.deployer
            .change_settings(space, hub.user, settings, None, false)
    };
    for other in OTHERS {
        let refused = with(other).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::SettingsInvalid, "{other:?}");
        assert!(refused.message.contains("`{env}/bin/hello`"), "{refused}");
    }
    let after = hub.reload(space).await;
    assert_eq!(
        (&after.settings, after.revision),
        (&before.settings, before.revision)
    );
    let changes = hub.store.list_changes(space, None, 10).await.unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(hub.starts(), starts);
    // More arguments are fine.
    let outcome = with(&["{env}/bin/hello", "--verbose"]).await.unwrap();
    let SettingsOutcome::Change(change) = outcome else {
        panic!("another command replaces the instances")
    };
    hub.succeeded(&change).await;
}

/// The space `sales` whose version 1 brings a program and whose version 2,
/// a built one, serves with a command of the space's own.
async fn built_with_a_command(hub: &Hub, command: &str) -> SpaceId {
    let space = new_space(hub, "sales", "rust").await;
    for (binary, more) in [(true, String::new()), (false, launch(&[command]))] {
        let own = bundle_with(hub, space, binary, &more).await;
        let ended = deploy_as(hub, space, own, hub.user).await;
        assert_eq!(ended.error_code, None);
    }
    space
}

async fn roll_back_keeping(hub: &Hub, space: SpaceId, keep: bool) -> Result<Change> {
    hub.deployer
        .activate_version(space, hub.user, 1, keep, by_a_person())
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_that_keeps_another_command_is_refused_at_the_request() {
    let (hub, _) = hub().await;
    let space = built_with_a_command(&hub, "{bundle}/dist/other").await;
    let starts = hub.starts();
    let refused = roll_back_keeping(&hub, space, true).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::SettingsInvalid, "{refused}");
    let changes = hub.store.list_changes(space, None, 10).await.unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(hub.starts(), starts);
    // With the settings of the version it goes.
    let change = roll_back_keeping(&hub, space, false).await.unwrap();
    hub.succeeded(&change).await;
}

/// A deployment that keeps the space's own settings is refused for them, and
/// not for the project file, which says nothing of the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_keeps_another_command_blames_the_space_s_own_settings() {
    let (hub, _) = hub().await;
    let space = built_with_a_command(&hub, "{bundle}/dist/other").await;
    let serving = hub.active_version(space).await;
    let own = bundle_with(&hub, space, true, "\n# another\n").await;
    let deploy = async |keep| {
        let from = DeployFrom::Bundle(own);
        let begun = hub
            .deployer
            .create_deployment_of(space, from, hub.user, false, keep, by_a_person())
            .await
            .unwrap();
        hub.finish(begun.id).await
    };
    let refused = error_of(&hub, &deploy(true).await);
    assert_eq!(refused.code, ErrorCode::SettingsInvalid, "{refused}");
    let says = &refused.message;
    assert!(!says.contains("openseat.toml"), "{says}");
    assert!(says.contains("`{env}/bin/hello`"), "{says}");
    assert!(
        says.contains("the space's own settings, which this deployment keeps")
            && says.contains(
                "change them with `openseat settings set`, or deploy without keeping them"
            ),
        "{says}"
    );
    assert_eq!(hub.active_version(space).await.id, serving.id);
    // Without them it goes.
    assert_eq!(deploy(false).await.error_code, None);
}

/// Says yes, and at the first question stores another command in the space:
/// after the request read the space, and before the change is applied.
struct ChangesTheCommand {
    store: Arc<TestStore>,
    done: std::sync::atomic::AtomicBool,
}

impl MayDeployBinary for ChangesTheCommand {
    fn may_deploy_binary(
        &self,
        _user: UserId,
        space: SpaceId,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<BinaryMay>> + Send + '_>> {
        Box::pin(async move {
            let mut stored = self.store.space(space).await.unwrap().unwrap();
            // Asked for the rollback, and not for the first deployment.
            if stored.active_version_id.is_some()
                && !self.done.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                stored.settings.launch.command = Some(vec!["{bundle}/dist/other".into()]);
                self.store.update_space(&stored).await.unwrap();
            }
            Some(BinaryMay::Yes)
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_that_keeps_a_command_set_meanwhile_is_refused_when_applied() {
    let hub = Hub::with_types(with_switch(true), types()).await;
    hub.deployer
        .set_may_deploy_binary(Arc::new(ChangesTheCommand {
            store: hub.store.clone(),
            done: std::sync::atomic::AtomicBool::new(false),
        }));
    let space = built_with_a_command(&hub, "{env}/bin/hello").await;
    let serving = hub.active_version(space).await;
    let starts = hub.starts();
    let change = roll_back_keeping(&hub, space, true).await.unwrap();
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.error_code, Some(ErrorCode::SettingsInvalid));
    assert_eq!(hub.active_version(space).await.id, serving.id);
    assert_eq!(hub.starts(), starts);
}

/// `binary` is a word anybody may use for a setting: only the built-in Rust
/// types take it for a program (the design lead's decision M1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setting_named_binary_of_another_type_is_no_program() {
    let hub = Hub::with_types(with_switch(false), types()).await;
    let asks = Asks::new();
    hub.deployer.set_may_deploy_binary(asks.clone());
    let space = new_space(&hub, "tool", "own-setting").await;
    let own = bundle(&hub, (space, "tool", "own-setting"), true, &elf("")).await;
    assert_eq!(deploy_as(&hub, space, own, hub.user).await.error_code, None);
    // A space without a type goes by the project file: `rust` asks at the
    // request, the operator's type does not.
    let untyped = new_space(&hub, "sales", "").await;
    let rust = bundle(&hub, (untyped, "sales", "rust"), true, &elf("")).await;
    let refused = hub
        .deployer
        .create_deployment(untyped, rust, hub.user, false)
        .await
        .unwrap_err();
    assert_not_allowed(&refused, "rust.allow_binary");
    let events = hub.events.kinds("binary.").len();
    let own = bundle(&hub, (untyped, "sales", "own-setting"), true, &elf("")).await;
    let ended = deploy_as(&hub, untyped, own, hub.user).await;
    assert_eq!(ended.error_code, None);
    assert_eq!(hub.events.kinds("binary.").len(), events);
    // The Python type has no such setting, and says so.
    let space = new_space(&hub, "nightly", "script-python").await;
    let own = bundle(&hub, (space, "nightly", "script-python"), true, &elf("")).await;
    let ended = deploy_as(&hub, space, own, hub.user).await;
    assert_eq!(ended.error_code, Some(ErrorCode::PlanInvalidProjectFile));
    assert!(asks.asked().is_empty());
    assert_eq!(hub.events.kinds("binary."), ["binary.refused"], "of `rust`");
}

/// A minute has one event for an account, also when the second refusal has
/// another reason. The Hub's own log has the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_codes_within_a_minute_give_one_event() {
    let (hub, asks) = hub().await;
    let space = new_space(&hub, "sales", "rust").await;
    let script = bundle(&hub, (space, "sales", "rust"), true, b"#!/bin/sh\n").await;
    asks.say(Some(BinaryMay::NoDeployBinary));
    let refused = hub
        .deployer
        .create_deployment(space, script, hub.user, false)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BinaryNotAllowed);
    asks.say(Some(BinaryMay::Yes));
    let ended = deploy_as(&hub, space, script, hub.user).await;
    assert_eq!(ended.error_code, Some(ErrorCode::BinaryNotElf));
    assert_eq!(hub.events.kinds("binary."), ["binary.refused"]);
    let event = hub.events.last("binary.refused").unwrap();
    assert_eq!(event.reason, Some(ErrorCode::BinaryNotAllowed));
}
