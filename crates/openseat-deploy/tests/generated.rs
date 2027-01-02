//! The `SECRET_KEY_BASE` that the Hub makes for a space whose environment is
//! a release of Elixir (EL-14): who gets it, who wins over it, and that it is
//! said nowhere. No Elixir runs here: the toolchain is a few files that the
//! real planner reads, and the fake backend builds and starts nothing.

mod common;

use common::*;
use openseat_content::{DefinitionSource, Limits, Registry};
use openseat_deploy::SettingsOutcome;
use openseat_dispatch::InstanceState;
use openseat_exec::env::BuildSettings;
use openseat_exec::fake::{Behaviour, FakeBackend};
use openseat_store::model::{Change, ChangeState, DeploymentState, GeneratedValue, MoveTo, Space};
use openseat_store::repo::{
    AccessRepo, BackendRepo, DeploymentRepo, GeneratedRepo, IntegrationRepo,
};
use openseat_types::api::Phase;
use openseat_types::api::rebuilds::{RebuildRequest, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::config::ElixirInterpreter;
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::plan::EnvironmentPlan;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

const NAME: &str = "SECRET_KEY_BASE";
const MIX_LOCK: &str = r#"%{
  "phoenix": {:hex, :phoenix, "1.8.1", "abababababababababababababababababababababababababababababababab", [:mix], [], "hexpm", "abababababababababababababababababababababababababababababababab"},
}
"#;
/// As long as Phoenix asks for.
const OWN: &str = "the-publishers-own-value-of-sixty-four-characters-0123456789-abcd";

/// A job in an environment of Elixir.
const JOB: &str = r#"
content_type(
    name = "elixir-job", api_version = 1, definition_version = "1.0.0",
    kind = "job",
)

def detect(bundle):
    return None

def plan(ctx):
    return job_plan(
        environment = elixir_mix(),
        run = run(command = ["{env}/bin/job"]),
    )
"#;

fn program(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The build settings of the tests with an Elixir toolchain, made in `dir`,
/// that says its version and does nothing else.
fn settings(dir: &Path) -> BuildSettings {
    let dir = std::fs::canonicalize(dir).unwrap().join("elixir-tools");
    program(
        &dir.join("elixir/bin/elixir"),
        "#!/bin/sh\necho 'Erlang/OTP 27 [erts-15.2.7]'\necho 'Elixir 1.18.4 (compiled with Erlang/OTP 27)'\n",
    );
    for file in [
        "elixir/bin/mix",
        "erlang/bin/erl",
        "mix/elixir/1-18-otp-27/rebar3",
    ] {
        program(&dir.join(file), "#!/bin/sh\nexit 1\n");
    }
    for made in [
        "elixir/lib",
        "erlang/lib",
        "mix/archives/hex-2.8.0/hex-2.8.0/ebin",
    ] {
        std::fs::create_dir_all(dir.join(made)).unwrap();
    }
    let mut settings = build_settings();
    settings.allowed_hosts.push("repo.hex.pm".to_owned());
    BuildSettings {
        elixir: vec![ElixirInterpreter {
            version: "1.18.4".into(),
            path: dir.join("elixir/bin/elixir"),
            erlang: dir.join("erlang"),
            mix_home: dir.join("mix"),
        }],
        ..settings
    }
}

/// A Hub process on the host, whose planner has the toolchain.
fn on(host: Host) -> Hub {
    let settings = settings(host.dir.path());
    Hub::on_with_settings(host, config(), settings)
}

async fn hub() -> Hub {
    on(Hub::host(Registry::builtin().unwrap()).await)
}

async fn elixir_space(hub: &Hub, name: &str) -> Space {
    hub.deployer
        .ensure_space(&name.parse().unwrap(), "elixir", None, None, hub.user)
        .await
        .unwrap()
        .0
}

fn project_of(name: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"elixir\"\n\n{more}")
}

fn files<'a>(project: &'a str, mix_exs: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("openseat.toml", project),
        ("mix.exs", mix_exs),
        ("mix.lock", MIX_LOCK),
    ]
}

async fn deploy(hub: &Hub, space: &Space, more: &str, mix_exs: &str) {
    let project = project_of(space.name.as_str(), more);
    hub.deploy(space.id, &files(&project, mix_exs)).await;
}

/// The space with its first version.
async fn deployed(hub: &Hub, name: &str) -> Space {
    let space = elixir_space(hub, name).await;
    deploy(hub, &space, "", "# one\n").await;
    space
}

/// The one ready instance, once there is one that is not `old`.
async fn ready(hub: &Hub, space: &Space, old: Option<&InstanceId>) -> InstanceId {
    hub.until("one ready instance", || async {
        let ready = hub.instances(space.id, InstanceState::Ready);
        ready.len() == 1 && Some(&ready[0]) != old
    })
    .await;
    hub.instances(space.id, InstanceState::Ready)[0].clone()
}

/// What `versions` shows of the toolchain; nothing else keeps the version of
/// Erlang/OTP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_keeps_the_versions_of_elixir_and_erlang() {
    let hub = hub().await;
    let space = deployed(&hub, "hello").await;
    let versions = hub.store.list_versions(space.id).await.unwrap();
    assert_eq!(
        versions[0].interpreter_version.as_deref(),
        Some("1.18.4 (Erlang/OTP 27)")
    );
}

/// The variable of the one ready instance.
async fn given(hub: &Hub, space: &Space) -> Option<String> {
    let instance = ready(hub, space, None).await;
    hub.spec_of(&instance).env.get(NAME).cloned()
}

async fn stored(hub: &Hub, space: &Space) -> Vec<GeneratedValue> {
    hub.store.generated_values(space.id).await.unwrap()
}

/// Lets the change succeed and answers with the variable of the instance
/// that came with it.
async fn after(hub: &Hub, space: &Space, old: &InstanceId, change: &Change) -> Option<String> {
    hub.succeeded(change).await;
    let instance = ready(hub, space, Some(old)).await;
    hub.spec_of(&instance).env.get(NAME).cloned()
}

async fn set(hub: &Hub, space: &Space, value: &str, force: bool) -> Change {
    hub.deployer
        .set_secret(space.id, hub.user, NAME, value, force)
        .await
        .unwrap()
}

async fn unset(hub: &Hub, space: &Space, force: bool) -> Change {
    hub.deployer
        .delete_secret(space.id, hub.user, NAME, force)
        .await
        .unwrap()
}

/// Puts a value in the place of the stored one that opens under no key, as
/// in a database that was copied without its keys.
async fn lose_the_key(hub: &Hub, space: &Space) -> Vec<GeneratedValue> {
    let was = stored(hub, space).await.remove(0);
    assert!(
        hub.store
            .reseal_generated_value(space.id, NAME, &was.key_id, "77", &was.ciphertext)
            .await
            .unwrap()
    );
    stored(hub, space).await
}

fn mix_environment() -> EnvironmentPlan {
    serde_json::from_value(serde_json::json!({"kind": "elixir_mix", "lockfile": "mix.lock"}))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_keeps_the_value_of_its_first_deployment() {
    let hub = hub().await;
    let space = elixir_space(&hub, "hello").await;
    assert!(stored(&hub, &space).await.is_empty());
    deploy(&hub, &space, "", "# one\n").await;
    let first = ready(&hub, &space, None).await;
    let value = given(&hub, &space).await.expect("the variable is given");
    // 48 random bytes in base64: what `mix phx.gen.secret` makes.
    assert_eq!(value.len(), 64);
    assert!(
        value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/'),
        "not base64"
    );
    let row = stored(&hub, &space).await;
    assert_eq!(row.len(), 1);
    assert_eq!(row[0].name, NAME);

    // A restart and a new version.
    let restart = hub.deployer.restart(space.id, hub.user).await.unwrap();
    let same = Some(value.clone());
    assert_eq!(after(&hub, &space, &first, &restart).await, same);
    let second = ready(&hub, &space, None).await;
    deploy(&hub, &space, "", "# two\n").await;
    let third = ready(&hub, &space, Some(&second)).await;
    assert_eq!(given(&hub, &space).await, same);
    // Back to the first version.
    let back = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    assert_eq!(after(&hub, &space, &third, &back).await, same);

    // Another Hub process, with nothing running: a request starts an
    // instance.
    let next = on(hub.host.clone());
    for (id, spec) in next.deployer.wanted_specs().await.unwrap().wanted {
        let _ = next
            .dispatcher
            .set_spec(id, spec, openseat_dispatch::Gate::ReadyFirst);
    }
    next.served_by(space.id).await;
    assert_eq!(given(&next, &space).await, same);
    // And in a galaxy.
    let galaxy = next.galaxy("analytics", next.user).await;
    next.move_space(space.id, MoveTo::Galaxy(galaxy), next.user)
        .await
        .unwrap();
    let wanted = next.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    let spec = wanted.template.instance_spec(&InstanceId::new()).unwrap();
    assert_eq!(spec.env.get("OPENSEAT_GALAXY").unwrap(), "analytics");
    assert_eq!(spec.env.get(NAME), Some(&value));
    // All of it with the one row.
    assert_eq!(stored(&hub, &space).await, row);

    // Another space has a value of its own.
    let other = deployed(&hub, "other").await;
    let theirs = given(&hub, &other).await.unwrap();
    assert_eq!(theirs.len(), 64);
    assert_ne!(theirs, value);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_moved_to_another_backend_keeps_its_value() {
    let host = Hub::host(Registry::builtin().unwrap()).await;
    let b = Scripted::new(FakeBackend::new());
    let tools = settings(host.dir.path());
    let others = vec![("b", b.clone())];
    let hub = Hub::on_set(host, config(), tools, platform(), "a", others);
    hub.store
        .sync_backends(
            &[("a".into(), "test".into()), ("b".into(), "test".into())],
            hub.now(),
        )
        .await
        .unwrap();
    hub.fake.share_moving_with(&b.fake);
    let operator = hub.administrator("operator").await;
    let space = deployed(&hub, "hello").await;
    let value = given(&hub, &space).await.unwrap();
    let request = RebuildRequest {
        spaces: vec![space.name.clone()],
        to_backend: Some("b".into()),
        ..RebuildRequest::default()
    };
    let moving = hub
        .deployer
        .start_rebuild(operator, request, &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move to end", || async {
        let now = hub.deployer.rebuild(moving.id).await.unwrap().unwrap();
        now.state != RebuildState::Running
    })
    .await;
    assert_eq!(hub.reload(space.id).await.backend.as_deref(), Some("b"));
    let started = b.fake.specs();
    assert!(!started.is_empty(), "nothing started on `b`");
    for spec in started {
        assert_eq!(spec.env.get(NAME), Some(&value));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_elixir_environment_gets_the_value() {
    let hub = hub().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    assert_eq!(given(&hub, &space).await, None);
    assert!(stored(&hub, &space).await.is_empty());
    assert_eq!(
        hub.deployer.provided_by_hub(&space).await.unwrap(),
        Vec::<String>::new()
    );
}

/// What a run of a job is given; a migration is a run too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_in_an_elixir_environment_gets_the_value() {
    let types = Registry::load(
        &[DefinitionSource::new("elixir-job.star", JOB)],
        Limits::default(),
    )
    .unwrap();
    let hub = on(Hub::host(types).await);
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "elixir-job",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = project_of("nightly", "").replace("\"elixir\"", "\"elixir-job\"");
    hub.deploy(space.id, &files(&project, "# one\n")).await;
    let run = |own: Option<&'static str>| {
        let (hub, space) = (&hub, &space);
        async move {
            if let Some(own) = own {
                hub.succeeded(&set(hub, space, own, false).await).await;
            }
            let run = hub
                .deployer
                .request_run(space.id, Some(hub.user))
                .await
                .unwrap();
            hub.run_ended(run.id).await;
            let specs = hub.fake.run_specs();
            let spec = specs.iter().find(|s| s.run_id == run.id).unwrap();
            spec.env.get(NAME).cloned()
        }
    };
    let value = run(None).await.expect("the run has the variable");
    assert_eq!(value.len(), 64);
    assert_eq!(run(None).await, Some(value));

    // A value that does not open: the run ends before anything starts, as
    // each does that the Hub itself could not start, and says what to do, no other value is made, and the secret helps.
    let sealed = lose_the_key(&hub, &space).await;
    let refused = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let refused = hub.run_ended(refused.id).await;
    assert_eq!(refused.state, RunState::Lost);
    assert_eq!(refused.reason, Some(ErrorCode::RunLost));
    let message = refused.message.unwrap();
    for part in ["`SECRET_KEY_BASE`", "id `77`", "set a secret of that name"] {
        assert!(message.contains(part), "{part}: {message}");
    }
    assert!(hub.fake.run_specs().iter().all(|s| s.run_id != refused.id));
    assert_eq!(stored(&hub, &space).await, sealed);
    assert_eq!(run(Some(OWN)).await.as_deref(), Some(OWN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_nodes_that_make_the_value_at_once_use_one() {
    let one = hub().await;
    let two = on(one.host.clone());
    let plan = mix_environment();
    for n in 0..24 {
        let space = elixir_space(&one, &format!("space-{n}")).await;
        let none = BTreeMap::new();
        let (given_one, given_two) = ([&none], [&none]);
        let (a, b) = tokio::join!(
            one.deployer.generated_env(&space, &plan, &given_one),
            two.deployer.generated_env(&space, &plan, &given_two),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a[NAME].len(), 64);
        assert!(a == b, "the two nodes use different values");
        assert_eq!(stored(&one, &space).await.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn making_it_leaves_the_secrets_revision_and_the_approval() {
    let hub = hub().await;
    // With a secret of that name the first version needs no value.
    let space = elixir_space(&hub, "hello").await;
    hub.succeeded(&set(&hub, &space, OWN, false).await).await;
    deploy(&hub, &space, "", "# one\n").await;
    assert!(stored(&hub, &space).await.is_empty());
    hub.succeeded(&unset(&hub, &space, true).await).await;
    // The removal made the value. It is taken away again, to be made by a
    // spec alone.
    hub.on_the_database("DELETE FROM space_generated_values")
        .await;
    let before = hub.reload(space.id).await;
    let approved = openseat_deploy::approval::everything(&before, hub.user, 1);
    hub.store
        .set_approved(space.id, &approved, 1)
        .await
        .unwrap();
    let approved = hub.store.space_hub(space.id).await.unwrap().approved;
    let hash = hub.dispatcher.status(space.id).unwrap().spec_hash;

    let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    assert_eq!(stored(&hub, &space).await.len(), 1);
    assert_eq!(hub.reload(space.id).await, before);
    let now = hub.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(now, approved);
    assert!(openseat_deploy::approval::is_approved(
        &now,
        &before,
        before.active_version_id
    ));
    // Nor does the value move the hash: nothing is replaced for it.
    assert_eq!(hash, Some(wanted.spec_hash));
    assert!(hub.store.list_secrets(space.id).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_and_then_a_variable_take_its_place() {
    let mut config = config();
    // The operator's default for every instance does not.
    config
        .default_env
        .insert(NAME.to_owned(), "the operator's".to_owned());
    let host = Hub::host(Registry::builtin().unwrap()).await;
    let tools = settings(host.dir.path());
    let hub = Hub::on_with_settings(host, config, tools);
    let space = deployed(&hub, "hello").await;
    let provided = async || {
        let space = hub.reload(space.id).await;
        hub.deployer.provided_by_hub(&space).await.unwrap()
    };
    let made = given(&hub, &space).await.expect("the Hub's value");
    assert_eq!(made.len(), 64);
    assert_eq!(provided().await, [NAME]);

    // The secret alone; the publisher sets one after an exposure.
    let old = ready(&hub, &space, None).await;
    let change = set(&hub, &space, OWN, false).await;
    assert_eq!(after(&hub, &space, &old, &change).await.unwrap(), OWN);
    assert!(hub.stops().contains(&old), "the exposed value still serves");
    assert!(provided().await.is_empty());

    // With a plain variable too, the secret wins; without the secret, the
    // variable.
    let variable = |value: Option<&'static str>| {
        let (hub, space) = (&hub, &space);
        async move {
            let old = ready(hub, space, None).await;
            let mut wanted = hub.reload(space.id).await.settings;
            wanted.launch.env.remove(NAME);
            if let Some(value) = value {
                wanted.launch.env.insert(NAME.into(), value.into());
            }
            let outcome = hub
                .deployer
                .change_settings(space.id, hub.user, wanted, None, false)
                .await
                .unwrap();
            let SettingsOutcome::Change(change) = outcome else {
                panic!("no instance is replaced")
            };
            after(hub, space, &old, &change).await.unwrap()
        }
    };
    assert_eq!(variable(Some("plain")).await, OWN);
    let old = ready(&hub, &space, None).await;
    let change = unset(&hub, &space, false).await;
    assert_eq!(after(&hub, &space, &old, &change).await.unwrap(), "plain");
    assert!(provided().await.is_empty());

    // Without both, the value from before.
    assert!(variable(None).await == made, "another value");
    assert_eq!(provided().await, [NAME]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_that_does_not_open_is_said_and_a_secret_takes_its_place() {
    let hub = hub().await;
    let space = deployed(&hub, "hello").await;
    let serving = ready(&hub, &space, None).await;
    let version = hub.active_version(space.id).await;
    let sealed = lose_the_key(&hub, &space).await;

    // A deployment ends, and says what to do. No new value is made.
    let project = project_of("hello", "");
    let built = hub.backend.prepares_begun();
    let begun = hub.begin(space.id, &files(&project, "# two\n")).await;
    let ended = hub.finish(begun.id).await;
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::StorageDatabaseUnavailable);
    assert_eq!(hub.backend.prepares_begun(), built, "said before the build");
    for part in [
        "`SECRET_KEY_BASE`",
        "set a secret of that name",
        "id `77`",
        "a plain variable of that name in `[launch] env`",
        "sign in again",
    ] {
        assert!(error.message.contains(part), "{part}: {}", error.message);
    }
    assert_eq!(stored(&hub, &space).await, sealed);
    hub.assert_serving(space.id, &version).await;
    assert!(!hub.stops().contains(&serving));

    // Nor does another Hub process start the space.
    let next = on(hub.host.clone());
    let specs = next.deployer.wanted_specs().await.unwrap();
    assert!(specs.wanted.is_empty());
    assert_eq!(specs.failed.len(), 1);
    assert!(specs.failed[0].1.message.contains(NAME));

    // The way out: the secret, tried first as any other. The broken value
    // is in nobody's way then.
    let change = set(&hub, &space, OWN, false).await;
    assert_eq!(after(&hub, &space, &serving, &change).await.unwrap(), OWN);
    deploy(&hub, &space, "", "# two\n").await;
    assert_eq!(given(&hub, &space).await.unwrap(), OWN);
    // Settings that replace nothing are stored.
    let mut wanted = hub.reload(space.id).await.settings;
    wanted.capacity.max_instances = Some(2);
    let outcome = hub
        .deployer
        .change_settings(space.id, hub.user, wanted, None, false)
        .await
        .unwrap();
    assert!(matches!(outcome, SettingsOutcome::Applied(..)));

    // The secret does not go while nothing can take its place.
    let ended = hub.finish_change(&unset(&hub, &space, false).await).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(hub.store.list_secrets(space.id).await.unwrap().len(), 1);
    assert_eq!(stored(&hub, &space).await, sealed);
}

/// A first deployment into a database whose keys are gone, as the message
/// says: a secret, then the deployment again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_never_started_gets_out_with_a_secret_too() {
    let hub = hub().await;
    let space = elixir_space(&hub, "hello").await;
    let none = BTreeMap::new();
    hub.deployer
        .generated_env(&space, &mix_environment(), &[&none])
        .await
        .unwrap();
    lose_the_key(&hub, &space).await;
    let project = project_of("hello", "");
    let begun = hub.begin(space.id, &files(&project, "# one\n")).await;
    let ended = hub.finish(begun.id).await;
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert!(error.message.contains(NAME), "{}", error.message);
    // A plain variable does it too, on a Hub that refuses secrets.
    let plain = format!("[launch]\nenv = {{ {NAME} = \"plain\" }}\n");
    deploy(&hub, &space, &plain, "# one\n").await;
    assert_eq!(given(&hub, &space).await.unwrap(), "plain");
    let old = ready(&hub, &space, None).await;
    let change = set(&hub, &space, OWN, false).await;
    assert_eq!(after(&hub, &space, &old, &change).await.unwrap(), OWN);
    deploy(&hub, &space, "", "# two\n").await;
    assert_eq!(given(&hub, &space).await.unwrap(), OWN);
}

/// Every text of every table, as SQLite has it.
async fn whole_database(hub: &Hub) -> Vec<u8> {
    let mut all = Vec::new();
    for name in ["hub.db", "hub.db-wal"] {
        all.extend(std::fs::read(hub.layout.data_dir().join(name)).unwrap_or_default());
    }
    all
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes.windows(text.len()).any(|w| w == text.as_bytes())
}

/// Keeps all that the Hub's own crates trace, at every level: each field of
/// each event and span, with where it was said.
#[derive(Clone, Default)]
struct Traced(Arc<Mutex<Vec<String>>>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

impl Traced {
    fn keep(&self, of: &str, record: impl FnOnce(&mut Fields)) {
        let mut fields = Fields(of.to_owned());
        record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }

    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl tracing::Subscriber for Traced {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("openseat")
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        self.keep(span.metadata().target(), |to| span.record(to));
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, more: &tracing::span::Record<'_>) {
        self.keep("a span", |to| more.record(to));
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        self.keep(event.metadata().target(), |to| event.record(to));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_value_is_in_no_answer_no_log_and_no_event() {
    // For the whole process: the Hub's tasks run on threads of their own.
    let traced = Traced::default();
    tracing::subscriber::set_global_default(traced.clone()).unwrap();
    let hub = hub().await;
    let space = deployed(&hub, "hello").await;
    let value = given(&hub, &space).await.expect("the variable is given");
    let first = ready(&hub, &space, None).await;
    let restart = hub.deployer.restart(space.id, hub.user).await.unwrap();
    after(&hub, &space, &first, &restart).await;
    // A start that fails, whose error carries the output, and a deployment
    // whose value does not open.
    hub.fake
        .push_behaviour(openseat_exec::fake::Behaviour::ExitsAtStart { code: 1 });
    let restart = hub.deployer.restart(space.id, hub.user).await.unwrap();
    let failed = hub.finish_change(&restart).await;
    let mut said = vec![format!("{:?}", hub.deployer.change_error(&failed))];
    lose_the_key(&hub, &space).await;
    let project = project_of("hello", "");
    let begun = hub.begin(space.id, &files(&project, "# two\n")).await;
    let ended = hub.finish(begun.id).await;
    said.push(format!("{:?}", hub.deployer.deployment_error(&ended)));

    for deployment in hub
        .store
        .list_deployments(space.id, None, 50)
        .await
        .unwrap()
    {
        let lines = hub.log_lines(deployment.id);
        assert!(!lines.is_empty());
        said.extend(lines);
        said.push(format!("{deployment:?}"));
    }
    said.push(format!("{:?}", hub.events.all()));
    said.push(format!("{:?}", hub.reload(space.id).await));
    said.push(format!("{:?}", hub.active_version(space.id).await));
    said.push(format!(
        "{:?}",
        hub.store.list_changes(space.id, None, 50).await.unwrap()
    ));
    said.push(format!("{:?}", hub.dispatcher.status(space.id)));
    said.push(format!(
        "{:?}",
        hub.deployer.provided_by_hub(&space).await.unwrap()
    ));
    // What the Hub traces is seen, from any thread and down to TRACE.
    std::thread::spawn(|| tracing::trace!(target: "openseat_deploy", "seen at TRACE"))
        .join()
        .unwrap();
    let traced = traced.all();
    assert!(traced.iter().any(|text| text.contains("seen at TRACE")));
    said.extend(traced);
    for text in said {
        assert!(!text.contains(&value), "the value is said");
    }
    // The plan, the settings and the rest are stored without it.
    if !hub.sqlite_only("the bytes of the database") {
        let bytes = whole_database(&hub).await;
        assert!(holds(&bytes, NAME), "the database was not read");
        assert!(!holds(&bytes, &value), "the value is stored in the clear");
    }
}

/// A space that goes takes its value along, and one that comes back under
/// the name has another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_space_takes_its_value_along() {
    let hub = hub().await;
    let space = deployed(&hub, "hello").await;
    let value = given(&hub, &space).await.unwrap();
    hub.deployer.delete_space(space.id, None).await.unwrap();
    assert!(stored(&hub, &space).await.is_empty());
    let id: SpaceId = space.id;
    let again = deployed(&hub, "hello").await;
    assert_ne!(again.id, id);
    assert!(given(&hub, &again).await.unwrap() != value);
}

/// The text of a start that was not ready in time, for a space of any type.
const NOT_READY: &str = "the new version did not start: the instance started with the new spec \
    did not become ready (instance.readiness_timeout); what ran before still runs. Read its \
    output, correct the cause and make the change again.";

/// EL-12: the Hub cannot set where the application listens, so a project
/// without the lines starts and is never ready. (Here for the toolchain of
/// this file.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_never_listens_is_told_the_lines() {
    let hub = hub().await;
    let space = deployed(&hub, "hello").await;
    let capacity = "[capacity]\nstartup_timeout = \"3s\"\n";
    let own = project_of("hello", capacity);
    let begin = async |behaviour: Behaviour, mix_exs: &str| {
        hub.fake.push_behaviour(behaviour);
        let begun = hub.begin(space.id, &files(&own, mix_exs)).await;
        // An instance that ends by itself can be over between two looks.
        hub.until("the start or the end", || async {
            let state = hub.deployment(begun.id).await.state;
            state == DeploymentState::Starting || state.is_terminal()
        })
        .await;
        hub.finish_as_time_passes(begun.id).await
    };

    let ended = begin(Behaviour::NeverReady, "# two\n").await;
    let error = hub
        .assert_failed(&ended, ErrorCode::InstanceReadinessTimeout, Phase::Start)
        .await;
    let hint = error.message.strip_prefix(NOT_READY).unwrap();
    let hint = hint
        .strip_prefix(" The previous version is still active. ")
        .unwrap();
    assert!(hint.contains("OPENSEAT_SOCKET") && hint.contains("`config/runtime.exs`"));
    // A runtime.exs beside it would switch these settings off.
    assert!(hint.contains("`config/releases.exs`, if it has only that"));
    assert!(hint.contains("If the project does not have them yet, add these lines"));
    assert!(
        hint.ends_with(
            r#"
if socket = System.get_env("OPENSEAT_SOCKET") do
  config :hello, HelloWeb.Endpoint,
    http: [ip: {:local, socket}, port: 0],
    server: true
end
"#
        ),
        "{hint}"
    );

    // One that ended by itself has another fault.
    let ended = begin(Behaviour::ExitsAtStart { code: 1 }, "# three\n").await;
    let error = hub
        .assert_failed(&ended, ErrorCode::InstanceExitedAtStart, Phase::Start)
        .await;
    assert!(!error.message.contains("socket"), "{}", error.message);

    // Another type is told no more. It is its first deployment.
    let space = hub.space("sales").await;
    hub.fake.push_behaviour(Behaviour::NeverReady);
    let project = project("sales", capacity);
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish_as_time_passes(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::InstanceReadinessTimeout, Phase::Start)
        .await;
    assert_eq!(
        error.message,
        format!("{NOT_READY} No version of this space is active yet.")
    );
}
