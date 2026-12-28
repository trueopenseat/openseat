//! Settings, secrets, rollbacks and restarts: what runs, what is stored,
//! and that the two agree after a change that failed.

mod common;

use common::*;
use openseat_deploy::SettingsOutcome;
use openseat_dispatch::InstanceState;
use openseat_exec::fake::Behaviour;
use openseat_store::model::{Change, ChangeKind, ChangeState, Space, Version};
use openseat_store::repo::{AccessRepo, DeploymentRepo, IntegrationRepo, PlacementRepo};
use openseat_types::error::ErrorCode;
use openseat_types::id::{ChangeId, InstanceId, VersionId};
use openseat_types::settings::SpaceSettings;
use openseat_types::units::Duration as SettingDuration;

async fn deployed(hub: &Hub, more: &str) -> (Space, Version) {
    let space = hub.space("sales").await;
    let project = project("sales", more);
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let version = hub.active_version(space.id).await;
    (space, version)
}

fn only_ready(hub: &Hub, space: &Space) -> InstanceId {
    let ready = hub.instances(space.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1, "{ready:?}");
    ready[0].clone()
}

/// Waits until the space has one ready instance and it is not `old`.
async fn replaced(hub: &Hub, space: &Space, old: &InstanceId) -> InstanceId {
    hub.until("the old instance to be replaced", || async {
        let ready = hub.instances(space.id, InstanceState::Ready);
        ready.len() == 1 && &ready[0] != old && hub.stops().contains(old)
    })
    .await;
    only_ready(hub, space)
}

/// What the database says the space runs is what the dispatcher wants.
async fn assert_in_step(hub: &Hub, space: &Space) {
    let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    assert_eq!(
        hub.dispatcher.status(space.id).unwrap().spec_hash,
        Some(wanted.spec_hash)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_that_stops_the_application_from_starting_changes_nothing() {
    let hub = Hub::new().await;
    let (space, version) = deployed(&hub, "").await;
    let instance = only_ready(&hub, &space);
    let good = hub
        .deployer
        .set_secret(space.id, hub.user, "DB_URL", "postgres://good", false)
        .await
        .unwrap();
    assert_eq!(good.kind, ChangeKind::Secrets);
    assert_eq!(good.state, ChangeState::Pending);
    hub.succeeded(&good).await;
    let instance = replaced(&hub, &space, &instance).await;
    assert_eq!(hub.spec_of(&instance).env["DB_URL"], "postgres://good");
    let before = hub.reload(space.id).await;
    assert_eq!(before.secrets_revision, 1);
    let stored = hub.store.secret(space.id, "DB_URL").await.unwrap().unwrap();
    // The value is not stored as it was given.
    assert!(!stored.ciphertext.windows(4).any(|w| w == b"good"));

    // The new value makes the application exit at start.
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    hub.backend
        .set_start_output(&["could not connect to postgres://bad"]);
    let bad = hub
        .deployer
        .set_secret(space.id, hub.user, "DB_URL", "postgres://bad", false)
        .await
        .unwrap();
    let ended = hub.finish_change(&bad).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::SettingsNewSpecNotReady));
    assert!(ended.finished_at.is_some());
    let error = hub.deployer.change_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::SettingsNewSpecNotReady);
    assert_eq!(error.log_tail, vec!["could not connect to postgres://bad"]);
    assert_eq!(
        error.detail.as_ref().unwrap()["reason"],
        "instance.exited_at_start"
    );
    let event = hub.events.last("change.failed").unwrap();
    assert_eq!(event.reason, Some(ErrorCode::SettingsNewSpecNotReady));
    assert_eq!(
        event.detail["log_tail"][0],
        "could not connect to postgres://bad"
    );

    // The existing instance keeps serving with the old value, and the
    // stored secret is the one that instance runs with.
    hub.assert_serving(space.id, &version).await;
    assert_eq!(only_ready(&hub, &space), instance);
    assert!(!hub.stops().contains(&instance));
    assert_eq!(hub.spec_of(&instance).env["DB_URL"], "postgres://good");
    let after = hub.reload(space.id).await;
    assert_eq!(after.secrets_revision, before.secrets_revision);
    assert_eq!(
        hub.store.secret(space.id, "DB_URL").await.unwrap().unwrap(),
        stored
    );
    assert_in_step(&hub, &space).await;

    // The same for a secret that would be deleted.
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let gone = hub
        .deployer
        .delete_secret(space.id, hub.user, "DB_URL", false)
        .await
        .unwrap();
    assert_eq!(hub.finish_change(&gone).await.state, ChangeState::Failed);
    assert!(
        hub.store
            .secret(space.id, "DB_URL")
            .await
            .unwrap()
            .is_some()
    );
    assert_in_step(&hub, &space).await;
    hub.assert_serving(space.id, &version).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_are_set_deleted_and_forced() {
    let hub = Hub::new().await;
    let (space, version) = deployed(&hub, "[launch]\nenv = { DB_URL = \"plain\" }\n").await;
    let first = only_ready(&hub, &space);
    assert_eq!(hub.spec_of(&first).env["DB_URL"], "plain");

    // A secret wins over a plain variable of the same name.
    let set = hub
        .deployer
        .set_secret(space.id, hub.user, "DB_URL", "secret", false)
        .await
        .unwrap();
    hub.succeeded(&set).await;
    let second = replaced(&hub, &space, &first).await;
    assert_eq!(hub.spec_of(&second).env["DB_URL"], "secret");
    assert_in_step(&hub, &space).await;

    // Deleting it brings the plain variable back.
    let deleted = hub
        .deployer
        .delete_secret(space.id, hub.user, "DB_URL", false)
        .await
        .unwrap();
    hub.succeeded(&deleted).await;
    let third = replaced(&hub, &space, &second).await;
    assert_eq!(hub.spec_of(&third).env["DB_URL"], "plain");
    assert!(hub.store.list_secrets(space.id).await.unwrap().is_empty());
    assert_eq!(hub.reload(space.id).await.secrets_revision, 2);

    // Reserved and malformed names, and a secret that is not there.
    for (name, code) in [
        ("OPENSEAT_URL", ErrorCode::SettingsReservedName),
        ("CONNECT_SERVER", ErrorCode::SettingsReservedName),
        ("PATH", ErrorCode::SettingsReservedName),
        ("1ST", ErrorCode::SettingsInvalid),
        ("A-B", ErrorCode::SettingsInvalid),
    ] {
        let error = hub
            .deployer
            .set_secret(space.id, hub.user, name, "x", false)
            .await
            .unwrap_err();
        assert_eq!(error.code, code, "{name}");
    }
    let error = hub
        .deployer
        .delete_secret(space.id, hub.user, "NOT_SET", false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestNotFound);

    // Forced: the stored value changes and the instances are replaced at
    // once, even though the replacement does not become ready.
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let forced = hub
        .deployer
        .set_secret(space.id, hub.user, "API_KEY", "rotated", true)
        .await
        .unwrap();
    let ended = hub.finish_change(&forced).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::SettingsNewSpecNotReady));
    assert!(hub.stops().contains(&third));
    assert!(
        hub.store
            .secret(space.id, "API_KEY")
            .await
            .unwrap()
            .is_some()
    );
    assert_in_step(&hub, &space).await;
    // Nothing runs now. The next request starts an instance, with the
    // stored value.
    assert!(hub.instances(space.id, InstanceState::Ready).is_empty());
    assert_eq!(hub.served_by(space.id).await, version.id);
    let fourth = only_ready(&hub, &space);
    assert_eq!(hub.spec_of(&fourth).env["API_KEY"], "rotated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_of_one_is_lenient_and_a_batch_that_changes_nothing_replaces_nothing() {
    use std::collections::BTreeMap;
    let hub = Hub::new().await;
    let (space, _) = deployed(&hub, "").await;
    let first = only_ready(&hub, &space);
    let none = BTreeMap::new();

    // Removing a secret that is not set, alone: no error, no new instance,
    // no new revision.
    let nothing = hub
        .deployer
        .change_secrets(space.id, hub.user, &none, &["NOT_SET".into()], false)
        .await
        .unwrap();
    hub.succeeded(&nothing).await;
    assert_eq!(only_ready(&hub, &space), first);
    assert!(!hub.stops().contains(&first));
    assert_eq!(hub.reload(space.id).await.secrets_revision, 0);

    // One name to set goes through the batch too.
    let one = BTreeMap::from([("API_KEY".to_owned(), "a".to_owned())]);
    let set = hub
        .deployer
        .change_secrets(space.id, hub.user, &one, &[], false)
        .await
        .unwrap();
    hub.succeeded(&set).await;
    let second = replaced(&hub, &space, &first).await;
    assert_eq!(hub.spec_of(&second).env["API_KEY"], "a");
    assert_eq!(hub.reload(space.id).await.secrets_revision, 1);

    // A removal of a set secret beside one that is not set removes the
    // first.
    let gone = hub
        .deployer
        .change_secrets(
            space.id,
            hub.user,
            &none,
            &["API_KEY".into(), "NOT_SET".into()],
            false,
        )
        .await
        .unwrap();
    hub.succeeded(&gone).await;
    let third = replaced(&hub, &space, &second).await;
    assert!(!hub.spec_of(&third).env.contains_key("API_KEY"));
    assert!(hub.store.list_secrets(space.id).await.unwrap().is_empty());
    assert_in_step(&hub, &space).await;

    // At most 100 names in one request.
    let many: Vec<String> = (0..=openseat_deploy::change::MAX_BATCH_SECRETS)
        .map(|n| format!("S{n}"))
        .collect();
    let error = hub
        .deployer
        .change_secrets(space.id, hub.user, &none, &many, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestInvalid);
    assert!(error.message.contains("100"), "{error:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_of_a_space_that_was_never_deployed_is_stored_and_used_by_its_first_version() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let set = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "t0", false)
        .await
        .unwrap();
    hub.succeeded(&set).await;
    assert_eq!(hub.starts(), 0);
    let error = hub.deployer.restart(space.id, hub.user).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::SpaceNotDeployed);

    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let instance = only_ready(&hub, &space);
    assert_eq!(hub.spec_of(&instance).env["TOKEN"], "t0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_title_and_self_access_go_with_settings_in_one_transaction() {
    use openseat_deploy::WithSettings;
    use openseat_store::repo::IntegrationRepo;
    let hub = Hub::new().await;
    let (space, _) = deployed(&hub, "[capacity]\nmax_instances = 2\n").await;
    let with = WithSettings {
        title: Some(Some("Titled".to_owned())),
        self_access: Some(true),
    };
    // Settings that restart the instances are refused with them, and
    // nothing is stored or started (M2 of the fourth review).
    let read = hub.reload(space.id).await;
    let mut restarting = read.settings.clone();
    restarting
        .launch
        .env
        .insert("MODE".to_owned(), "x".to_owned());
    let error = hub
        .deployer
        .change_settings_with(
            space.id,
            hub.user,
            restarting,
            Some(read.revision),
            false,
            Some(&with),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestInvalid, "{error:?}");
    assert_eq!(hub.reload(space.id).await, read);
    assert!(!hub.store.space_hub(space.id).await.unwrap().self_access);
    assert!(
        hub.store
            .list_changes(space.id, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // A stale revision stores none of them.
    let mut settings = read.settings.clone();
    settings.capacity.max_instances = Some(3);
    let error = hub
        .deployer
        .change_settings_with(
            space.id,
            hub.user,
            settings.clone(),
            Some(read.revision - 1),
            false,
            Some(&with),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictRevision);
    assert_eq!(hub.reload(space.id).await, read);
    // Settings that apply at once are stored with them.
    let outcome = hub
        .deployer
        .change_settings_with(
            space.id,
            hub.user,
            settings.clone(),
            Some(read.revision),
            false,
            Some(&with),
        )
        .await
        .unwrap();
    let SettingsOutcome::Applied(stored, _) = outcome else {
        panic!("a dispatch-only change is applied at once: {outcome:?}");
    };
    assert_eq!(stored.revision, read.revision + 1);
    let now = hub.reload(space.id).await;
    assert_eq!(now.settings, settings);
    assert_eq!(now.title.as_deref(), Some("Titled"));
    assert!(hub.store.space_hub(space.id).await.unwrap().self_access);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_settings_apply_at_once_and_restart_nothing() {
    let hub = Hub::new().await;
    let (space, version) = deployed(&hub, "[capacity]\nmax_instances = 2\n").await;
    let instance = only_ready(&hub, &space);
    let starts = hub.starts();

    let mut settings = hub.reload(space.id).await.settings;
    settings.capacity.max_instances = Some(3);
    settings.capacity.idle_timeout = Some(SettingDuration::from_secs(60));
    settings.capacity.assignment = Some(openseat_types::settings::Assignment::Spread);
    settings.session.max_sessions_per_user = Some(4);
    settings.retention.versions_kept = Some(9);
    let revision = hub.reload(space.id).await.revision;
    // `PATCH /spaces/{name}` asks first, to take a title with them.
    assert!(
        !hub.deployer
            .settings_need_change(space.id, &settings)
            .await
            .unwrap()
    );
    let outcome = hub
        .deployer
        .change_settings(space.id, hub.user, settings.clone(), Some(revision), false)
        .await
        .unwrap();
    let SettingsOutcome::Applied(stored, _) = outcome else {
        panic!("a dispatch-only change is applied at once: {outcome:?}");
    };
    assert_eq!(stored.settings, settings);
    assert_eq!(stored.revision, revision + 1);
    assert_eq!(hub.reload(space.id).await.settings, settings);
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert_eq!(hub.starts(), starts);
    assert!(hub.stops().is_empty());
    assert_eq!(only_ready(&hub, &space), instance);
    assert!(
        hub.store
            .list_changes(space.id, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_in_step(&hub, &space).await;
    hub.assert_serving(space.id, &version).await;

    // A stale revision is refused, as `If-Match` requires.
    let error = hub
        .deployer
        .change_settings(space.id, hub.user, settings.clone(), Some(revision), false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictRevision);

    // Values that break a rule, a limit or a reserved name are refused
    // and nothing is stored.
    let refused = |change: fn(&mut SpaceSettings)| {
        let mut bad = settings.clone();
        change(&mut bad);
        bad
    };
    for (bad, code) in [
        (
            refused(|s| s.capacity.max_instances = Some(0)),
            ErrorCode::SettingsInvalid,
        ),
        (
            refused(|s| s.capacity.max_instances = Some(500)),
            ErrorCode::PlanLimitExceeded,
        ),
        (
            refused(|s| {
                s.launch.env.insert("OPENSEAT_SPACE".into(), "x".into());
            }),
            ErrorCode::SettingsReservedName,
        ),
        (
            refused(|s| s.launch.command = Some(vec!["run".into(), "{port}".into()])),
            ErrorCode::SettingsInvalid,
        ),
    ] {
        let error = hub
            .deployer
            .change_settings(space.id, hub.user, bad, None, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, code);
    }
    assert_eq!(hub.reload(space.id).await.settings, settings);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_settings_replace_instances_ready_first_and_are_kept_only_if_that_works() {
    let hub = Hub::new().await;
    let (space, version) = deployed(&hub, "").await;
    let first = only_ready(&hub, &space);
    let original = hub.reload(space.id).await.settings;

    let mut settings = original.clone();
    settings
        .launch
        .env
        .insert("LOG_LEVEL".into(), "debug".into());
    settings.resources.cpu = Some(2.0);
    // `PATCH /spaces/{name}` asks first, and refuses a title with them.
    assert!(
        hub.deployer
            .settings_need_change(space.id, &settings)
            .await
            .unwrap()
    );
    let outcome = hub
        .deployer
        .change_settings(space.id, hub.user, settings.clone(), None, false)
        .await
        .unwrap();
    let SettingsOutcome::Change(change) = outcome else {
        panic!("a launch setting is a change to follow: {outcome:?}");
    };
    assert_eq!(change.kind, ChangeKind::Settings);
    // Until the new instance is ready the stored settings are the old.
    hub.succeeded(&change).await;
    assert_eq!(hub.reload(space.id).await.settings, settings);
    let second = replaced(&hub, &space, &first).await;
    let spec = hub.spec_of(&second);
    assert_eq!(spec.env["LOG_LEVEL"], "debug");
    assert_eq!(spec.limits.cpu, 2.0);
    assert_in_step(&hub, &space).await;

    // A change whose instance never becomes ready is not kept.
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 2 });
    let mut broken = settings.clone();
    broken.launch.command = Some(vec!["{env}/bin/python".into(), "missing.py".into()]);
    let SettingsOutcome::Change(change) = hub
        .deployer
        .change_settings(space.id, hub.user, broken, None, false)
        .await
        .unwrap()
    else {
        panic!("a launch setting is a change to follow");
    };
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::SettingsNewSpecNotReady));
    assert_eq!(hub.reload(space.id).await.settings, settings);
    assert_eq!(only_ready(&hub, &space), second);
    assert!(!hub.stops().contains(&second));
    assert_in_step(&hub, &space).await;
    hub.assert_serving(space.id, &version).await;

    // Settings of a space that was never deployed are stored as they are.
    let empty = hub.space("empty").await;
    assert!(
        !hub.deployer
            .settings_need_change(empty.id, &settings)
            .await
            .unwrap()
    );
    let outcome = hub
        .deployer
        .change_settings(empty.id, hub.user, settings.clone(), None, false)
        .await
        .unwrap();
    assert!(matches!(outcome, SettingsOutcome::Applied(..)));
    assert_eq!(hub.reload(empty.id).await.settings, settings);
}

/// Runs a settings change that replaces the instances, and lets `other`
/// write to the stored space, as another person would, while it rolls out.
/// Returns the change, ended.
async fn rollout_with_another_writer(
    hub: &Hub,
    space: &Space,
    settings: SpaceSettings,
    other: impl Fn(&mut SpaceSettings),
) -> openseat_store::model::Change {
    // The new instance takes several probes to be ready: the rollout lasts.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let SettingsOutcome::Change(change) = hub
        .deployer
        .change_settings(space.id, hub.user, settings, None, false)
        .await
        .unwrap()
    else {
        panic!("a launch setting is a change to follow");
    };
    during_rollout(hub, space, &change, other).await
}

/// Lets `other` write to the stored space, as another person would, once the
/// rollout of `change` has begun, and then lets time pass until `change`
/// ends. Returns the change, ended.
async fn during_rollout(
    hub: &Hub,
    space: &Space,
    change: &openseat_store::model::Change,
    other: impl Fn(&mut SpaceSettings),
) -> openseat_store::model::Change {
    // The rollout has begun: the new spec is with the dispatcher.
    hub.until("the rollout to begin", || async {
        hub.dispatcher
            .status(space.id)
            .is_some_and(|status| status.changing)
    })
    .await;
    store_another_key(hub, space, other).await;
    run_until_ended(hub, &[change]).await;
    hub.finish_change(change).await
}

/// Another person stores a key of the space, on the revision they read.
async fn store_another_key(hub: &Hub, space: &Space, other: impl Fn(&mut SpaceSettings)) {
    use openseat_store::repo::SpaceRepo;
    for _ in 0..20 {
        let mut now = hub.reload(space.id).await;
        other(&mut now.settings);
        match hub.store.update_space(&now).await {
            Ok(_) => return,
            Err(openseat_store::repo::StoreError::Conflict) => continue,
            Err(e) => panic!("{e}"),
        }
    }
    panic!("another person's key was not stored");
}

/// Time passes, a second at a time, until every change has ended.
async fn run_until_ended(hub: &Hub, changes: &[&openseat_store::model::Change]) {
    for _ in 0..4000 {
        let mut ended = true;
        for change in changes {
            ended &= hub
                .store
                .change(change.id)
                .await
                .unwrap()
                .unwrap()
                .state
                .is_terminal();
        }
        if ended {
            return;
        }
        hub.clock.advance(std::time::Duration::from_secs(1));
        hub.breathe().await;
    }
}

/// DB-28 (1) and DB-29 (2): the change carries keys and their values, and
/// lays them on the settings as they stand where it stores them, after the
/// rollout; and the instances, which were given the settings without the
/// other person's keys, are brought to what is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setting_another_person_set_during_a_rollout_stays() {
    let hub = Hub::new().await;
    let (space, _version) = deployed(&hub, "").await;
    let first = only_ready(&hub, &space);
    let mut settings = hub.reload(space.id).await.settings;
    settings
        .launch
        .env
        .insert("LOG_LEVEL".into(), "debug".into());
    let change = rollout_with_another_writer(&hub, &space, settings, |s| {
        s.capacity.max_instances = Some(3);
        s.retention.versions_kept = Some(7);
        // A key that replaces the instances too.
        s.launch.env.insert("OTHER".into(), "1".into());
    })
    .await;
    assert_eq!(
        change.state,
        ChangeState::Succeeded,
        "{:?}",
        hub.deployer.change_error(&change)
    );
    let stored = hub.reload(space.id).await.settings;
    assert_eq!(
        stored.launch.env.get("LOG_LEVEL").map(String::as_str),
        Some("debug")
    );
    assert_eq!(
        stored.launch.env.get("OTHER").map(String::as_str),
        Some("1")
    );
    assert_eq!(stored.capacity.max_instances, Some(3), "{stored:?}");
    assert_eq!(stored.retention.versions_kept, Some(7), "{stored:?}");
    // What runs holds both changes.
    hub.until("the instances to follow the stored settings", || async {
        let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
        hub.dispatcher.status(space.id).unwrap().spec_hash == Some(wanted.spec_hash)
            && hub.instances(space.id, InstanceState::Ready).len() == 1
    })
    .await;
    let running = only_ready(&hub, &space);
    assert_ne!(running, first);
    let env = hub.spec_of(&running).env;
    assert_eq!(env["LOG_LEVEL"], "debug");
    assert_eq!(env["OTHER"], "1");
    assert_in_step(&hub, &space).await;
}

/// DB-29 (3): two changes that are each valid alone are not stored as
/// settings no deployment accepts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_changes_that_are_valid_alone_but_not_together_are_not_stored() {
    let hub = Hub::new().await;
    let (space, _version) =
        deployed(&hub, "[capacity]\nmin_instances = 1\nmax_instances = 4\n").await;
    let before = hub.reload(space.id).await.settings;
    // This person lowers the most, and restarts the instances with it.
    let mut settings = before.clone();
    settings.capacity.max_instances = Some(2);
    settings.launch.env.insert("MODE".into(), "x".into());
    // Another person raises the least: valid with a most of 4.
    let change = rollout_with_another_writer(&hub, &space, settings, |s| {
        s.capacity.min_instances = Some(3);
    })
    .await;
    assert_eq!(change.state, ChangeState::Failed);
    assert_eq!(
        change.error_code,
        Some(ErrorCode::ConflictRevision),
        "{:?}",
        hub.deployer.change_error(&change)
    );
    let stored = hub.reload(space.id).await.settings;
    assert_eq!(stored.capacity.min_instances, Some(3));
    assert_eq!(stored.capacity.max_instances, Some(4), "{stored:?}");
    assert!(!stored.launch.env.contains_key("MODE"), "{stored:?}");
    // What runs is what is stored.
    hub.until("the instances to follow the stored settings", || async {
        let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
        hub.dispatcher.status(space.id).unwrap().spec_hash == Some(wanted.spec_hash)
    })
    .await;
    for instance in hub.instances(space.id, InstanceState::Ready) {
        assert!(!hub.spec_of(&instance).env.contains_key("MODE"));
    }
}

/// DB-29 (4): the owner's approval is recorded for the settings of the
/// change, not for settings that hold another person's key as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_approval_is_not_recorded_for_settings_that_hold_more() {
    use openseat_store::repo::IntegrationRepo;
    let hub = Hub::new().await;
    let (space, _version) = deployed(&hub, "").await;
    let digest = |s: &Space| openseat_deploy::approval::settings_digest(&s.settings);
    let approved_at_first = hub.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(
        approved_at_first.settings,
        Some(digest(&hub.reload(space.id).await))
    );

    // Alone, the change is approved.
    let mut settings = hub.reload(space.id).await.settings;
    settings.launch.env.insert("A".into(), "1".into());
    let change = rollout_with_another_writer(&hub, &space, settings, |_| {}).await;
    assert_eq!(change.state, ChangeState::Succeeded);
    assert!(hub.deployer.change_note(&change).is_none());
    let now = hub.reload(space.id).await;
    let approved = hub.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(approved.settings, Some(digest(&now)));

    // With another person's key in the stored settings, it is not.
    let mut settings = now.settings.clone();
    settings.launch.env.insert("B".into(), "2".into());
    let change = rollout_with_another_writer(&hub, &space, settings, |s| {
        s.capacity.max_instances = Some(3);
    })
    .await;
    assert_eq!(change.state, ChangeState::Succeeded);
    let after = hub.reload(space.id).await;
    assert_eq!(after.settings.capacity.max_instances, Some(3));
    let kept = hub.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(
        kept.settings, approved.settings,
        "the approval stays as it was"
    );
    assert_ne!(kept.settings, Some(digest(&after)));
    let note = hub
        .deployer
        .change_note(&change)
        .expect("the change says so");
    assert!(note.contains("approval"), "{note}");
}

/// DB-31 (1): what a change made is worked out from the revision it was
/// prepared on and its own keys. A key another person stores after the
/// agreement and before the change takes the space's gate is not covered by
/// the owner's approval: it is not recorded, and the change says so, and
/// that survives in the change's row (DB-31 (4)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_stored_between_the_agreement_and_the_start_is_not_approved() {
    let hub = Hub::new().await;
    let (space, _version) = deployed(&hub, "").await;
    let digest = |s: &Space| openseat_deploy::approval::settings_digest(&s.settings);
    let approved = hub.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(approved.settings, Some(digest(&hub.reload(space.id).await)));

    // A restart holds the space's gate while it rolls out.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let restart = hub.deployer.restart(space.id, hub.user).await.unwrap();
    hub.until("the rollout to begin", || async {
        hub.dispatcher
            .status(space.id)
            .is_some_and(|status| status.changing)
    })
    .await;
    // The change is agreed on the revision read now, and waits for the gate.
    let read = hub.reload(space.id).await;
    let mut settings = read.settings.clone();
    settings.launch.env.insert("MINE".into(), "1".into());
    let SettingsOutcome::Change(change) = hub
        .deployer
        .change_settings(space.id, hub.user, settings, Some(read.revision), false)
        .await
        .unwrap()
    else {
        panic!("a launch setting is a change to follow");
    };
    // Another person stores a key before the change starts.
    store_another_key(&hub, &space, |s| s.retention.versions_kept = Some(7)).await;
    run_until_ended(&hub, &[&restart, &change]).await;
    let change = hub.finish_change(&change).await;
    assert_eq!(
        change.state,
        ChangeState::Succeeded,
        "{:?}",
        hub.deployer.change_error(&change)
    );
    let after = hub.reload(space.id).await;
    assert_eq!(after.settings.retention.versions_kept, Some(7));
    assert!(after.settings.launch.env.contains_key("MINE"));
    let kept = hub.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(kept.settings, approved.settings, "no approval was recorded");
    let note = hub
        .deployer
        .change_note(&change)
        .expect("the change says so");
    assert!(note.contains("approval"), "{note}");
    // The note is in the change's row, not only in this process.
    let row = hub.store.change(change.id).await.unwrap().unwrap();
    assert_eq!(row.note.as_deref(), Some(note.as_str()));
}

/// DB-31 (2): a rollback that keeps the settings lays nothing back that was
/// read before the rollout: a key another person stored meanwhile stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_that_keeps_settings_keeps_a_key_stored_during_the_rollout() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let one = project("sales", "[capacity]\nmax_instances = 2\n");
    let two = project("sales", "[capacity]\nmax_instances = 4\n");
    hub.deploy(space.id, &fastapi_files(&one, MAIN_PY)).await;
    let v1 = hub.active_version(space.id).await;
    hub.deploy(space.id, &fastapi_files(&two, "# two\n")).await;
    hub.until("one ready instance", || async {
        hub.instances(space.id, InstanceState::Ready).len() == 1
    })
    .await;
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let change = during_rollout(&hub, &space, &change, |s| {
        s.retention.versions_kept = Some(7);
    })
    .await;
    assert_eq!(
        change.state,
        ChangeState::Succeeded,
        "{:?}",
        hub.deployer.change_error(&change)
    );
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(v1.id));
    assert_eq!(
        stored.settings.retention.versions_kept,
        Some(7),
        "{stored:?}"
    );
    assert_eq!(stored.settings.capacity.max_instances, Some(4));
    // What runs follows what is stored.
    hub.until("the instances to follow the stored settings", || async {
        let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
        hub.dispatcher.status(space.id).unwrap().spec_hash == Some(wanted.spec_hash)
    })
    .await;
}

/// DB-31 (3): where settings are stored at once, the answer carries the note
/// when the owner's approval was not recorded, and does not when it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_answer_of_settings_stored_at_once_says_when_no_approval_was_recorded() {
    let hub = Hub::new().await;
    let mut saw_note = false;
    for round in 0..10 {
        let space = hub.space(&format!("never-{round}")).await;
        let read = hub.reload(space.id).await;
        let mut tasks = Vec::new();
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(16));
        for n in 0..16 {
            let start = start.clone();
            let deployer = hub.deployer.clone();
            let user = hub.user;
            let mut settings = read.settings.clone();
            settings.launch.env.insert(format!("KEY_{n}"), "x".into());
            let (id, revision) = (space.id, read.revision);
            tasks.push(tokio::spawn(async move {
                start.wait().await;
                let outcome = deployer
                    .change_settings(id, user, settings.clone(), Some(revision), false)
                    .await;
                (settings, outcome)
            }));
        }
        for task in tasks {
            let (asked, outcome) = task.await.unwrap();
            let Ok(SettingsOutcome::Applied(stored, note)) = outcome else {
                continue;
            };
            // The note is there exactly when the stored settings hold more.
            assert_eq!(
                note.is_none(),
                stored.settings == asked,
                "{note:?} {:?}",
                stored.settings
            );
            if let Some(note) = note {
                assert!(note.contains("approval"), "{note}");
                saw_note = true;
            }
        }
        if saw_note {
            break;
        }
    }
    assert!(saw_note, "no answer carried the note in ten rounds");

    // Alone, a change is approved and says nothing.
    let alone = hub.space("alone").await;
    let mut settings = hub.reload(alone.id).await.settings;
    settings.launch.env.insert("ONLY".into(), "1".into());
    let SettingsOutcome::Applied(stored, note) = hub
        .deployer
        .change_settings(alone.id, hub.user, settings, None, false)
        .await
        .unwrap()
    else {
        panic!("nothing runs: stored at once");
    };
    assert_eq!(note, None);
    assert_eq!(
        hub.store
            .space_hub(alone.id)
            .await
            .unwrap()
            .approved
            .settings,
        Some(openseat_deploy::approval::settings_digest(&stored.settings))
    );
}

/// DB-29 (1): a space that was never deployed has its settings stored as
/// keys, never whole: a change that passed `If-Match` together with another
/// one does not remove its key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_made_at_once_to_a_space_never_deployed_keep_every_key() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let read = hub.reload(space.id).await;
    let mut tasks = Vec::new();
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(32));
    for n in 0..32 {
        let start = start.clone();
        let deployer = hub.deployer.clone();
        let user = hub.user;
        let mut settings = read.settings.clone();
        settings.launch.env.insert(format!("KEY_{n}"), "x".into());
        let id = space.id;
        let revision = read.revision;
        tasks.push(tokio::spawn(async move {
            start.wait().await;
            deployer
                .change_settings(id, user, settings, Some(revision), false)
                .await
                .map(|_| n)
        }));
    }
    let mut made = Vec::new();
    for task in tasks {
        match task.await.unwrap() {
            Ok(n) => made.push(n),
            Err(e) => assert_eq!(e.code, ErrorCode::ConflictRevision, "{e:?}"),
        }
    }
    assert!(!made.is_empty());
    let stored = hub.reload(space.id).await.settings;
    for n in made {
        assert!(
            stored.launch.env.contains_key(&format!("KEY_{n}")),
            "KEY_{n} was answered and lost: {stored:?}"
        );
    }
}

/// DB-28 (2): that a secret must be there, or must not be, is decided in the
/// transaction that stores it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_that_is_not_as_noted_is_not_stored() {
    use openseat_store::repo::AccessRepo;
    let hub = Hub::new().await;
    let space = hub.space("noted").await;
    // Noted as there, and it is not: the change fails, and stores nothing.
    let change = hub
        .deployer
        .set_secret_expecting(space.id, hub.user, "TOKEN", "v", false, Some(true))
        .await
        .unwrap();
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert!(hub.store.secret(space.id, "TOKEN").await.unwrap().is_none());
    // Noted as not there, and it is not: stored.
    let change = hub
        .deployer
        .set_secret_expecting(space.id, hub.user, "TOKEN", "v", false, Some(false))
        .await
        .unwrap();
    hub.succeeded(&change).await;
    assert!(hub.store.secret(space.id, "TOKEN").await.unwrap().is_some());
    // Noted as not there, and another person made it: refused.
    let change = hub
        .deployer
        .set_secret_expecting(space.id, hub.user, "TOKEN", "w", false, Some(false))
        .await
        .unwrap();
    assert_eq!(hub.finish_change(&change).await.state, ChangeState::Failed);
    // A removal noted as there is made once; a second finds it gone.
    let change = hub
        .deployer
        .delete_secret_expecting(space.id, hub.user, "TOKEN", false, Some(true))
        .await
        .unwrap();
    hub.succeeded(&change).await;
    assert!(hub.store.secret(space.id, "TOKEN").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_restores_the_versions_settings_unless_they_are_kept() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let one = project(
        "sales",
        "[capacity]\nmax_instances = 2\n\n[launch]\nenv = { GREETING = \"one\" }\n",
    );
    let two = project(
        "sales",
        "[capacity]\nmax_instances = 4\n\n[launch]\nenv = { GREETING = \"two\" }\n",
    );
    hub.deploy(space.id, &fastapi_files(&one, MAIN_PY)).await;
    let v1 = hub.active_version(space.id).await;
    hub.deploy(space.id, &fastapi_files(&two, "# two\n")).await;
    let v2 = hub.active_version(space.id).await;
    assert_eq!((v1.number, v2.number), (1, 2));
    hub.until("one ready instance", || async {
        hub.instances(space.id, InstanceState::Ready).len() == 1
    })
    .await;
    let on_two = only_ready(&hub, &space);
    assert_eq!(hub.spec_of(&on_two).env["GREETING"], "two");

    // Back to version 1, with the settings it was activated with.
    let change = hub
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
    assert_eq!(change.kind, ChangeKind::Rollback);
    hub.succeeded(&change).await;
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(v1.id));
    assert_eq!(stored.settings, v1.settings);
    assert_eq!(stored.settings.capacity.max_instances, Some(2));
    let on_one = replaced(&hub, &space, &on_two).await;
    let spec = hub.spec_of(&on_one);
    assert_eq!(spec.env["GREETING"], "one");
    assert_eq!(spec.env["OPENSEAT_VERSION"], "1");
    assert_eq!(spec.bundle_path, hub.layout.bundle(space.id, v1.bundle_id));
    hub.assert_serving(space.id, &v1).await;
    assert_in_step(&hub, &space).await;
    // No version was made or lost.
    assert_eq!(hub.store.list_versions(space.id).await.unwrap().len(), 2);

    // Forward to version 2, keeping the settings in effect now.
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            2,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(v2.id));
    assert_eq!(stored.settings, v1.settings);
    let back_on_two = replaced(&hub, &space, &on_one).await;
    let spec = hub.spec_of(&back_on_two);
    assert_eq!(spec.env["GREETING"], "one");
    assert_eq!(spec.env["OPENSEAT_VERSION"], "2");
    hub.assert_serving(space.id, &v2).await;

    // A rollback whose instance does not start leaves version 2 active.
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let change = hub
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
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(v2.id));
    assert_eq!(stored.settings, v1.settings);
    hub.assert_serving(space.id, &v2).await;
    assert_in_step(&hub, &space).await;

    let error = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            7,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestNotFound);
}

/// A rollback a review showed is made on the versions as shown: by the id of
/// the version, with the version that serves as it was, and with no change of
/// the space that is not over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_as_shown_is_refused_when_the_versions_or_the_changes_are_not_as_shown() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let one = project("sales", "[capacity]\nmax_instances = 2\n");
    let two = project("sales", "[capacity]\nmax_instances = 4\n");
    hub.deploy(space.id, &fastapi_files(&one, MAIN_PY)).await;
    let v1 = hub.active_version(space.id).await;
    hub.deploy(space.id, &fastapi_files(&two, "# two\n")).await;
    let v2 = hub.active_version(space.id).await;

    // Another version serves than the one the review gave.
    let error = hub
        .deployer
        .activate_version_shown(
            space.id,
            hub.user,
            v1.id,
            Some(v1.id),
            false,
            None,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ReviewObjectChanged);
    // A version of no space of this name.
    let error = hub
        .deployer
        .activate_version_shown(
            space.id,
            hub.user,
            VersionId::new(),
            Some(v2.id),
            false,
            None,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ReviewObjectChanged);
    // A change of the space that is not over.
    let pending = Change {
        id: ChangeId::new(),
        created_at: 0,
        updated_at: 0,
        revision: 1,
        space_id: space.id,
        user_id: hub.user,
        kind: ChangeKind::Settings,
        state: ChangeState::Pending,
        error_code: None,
        finished_at: None,
        note: None,
    };
    hub.store.insert_change(&pending).await.unwrap();
    let error = hub
        .deployer
        .activate_version_shown(
            space.id,
            hub.user,
            v1.id,
            Some(v2.id),
            false,
            None,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ReviewObjectChanged);
    assert_eq!(hub.reload(space.id).await.active_version_id, Some(v2.id));
    let mut over = pending;
    over.state = ChangeState::Failed;
    hub.store
        .update_change(&over, ChangeState::Pending)
        .await
        .unwrap();

    // As shown: version 1 comes back, with its settings.
    let change = hub
        .deployer
        .activate_version_shown(
            space.id,
            hub.user,
            v1.id,
            Some(v2.id),
            false,
            None,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    assert_eq!(change.kind, ChangeKind::Rollback);
    hub.succeeded(&change).await;
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(v1.id));
    assert_eq!(stored.settings.capacity.max_instances, Some(2));
}

/// A rollback as shown that brings settings back is made on the space as it
/// was shown, by its revision; one that keeps them is not stopped by a change
/// of them, and keeps the space's own settings from its start to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_as_shown_follows_the_revision_only_when_settings_come_back() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let one = project(
        "sales",
        "[capacity]\nmax_instances = 2\n\n[launch]\nenv = { GREETING = \"one\" }\n",
    );
    let two = project(
        "sales",
        "[capacity]\nmax_instances = 4\n\n[launch]\nenv = { GREETING = \"two\" }\n",
    );
    hub.deploy(space.id, &fastapi_files(&one, MAIN_PY)).await;
    let v1 = hub.active_version(space.id).await;
    hub.deploy(space.id, &fastapi_files(&two, "# two\n")).await;
    let v2 = hub.active_version(space.id).await;
    let shown = hub.reload(space.id).await;
    // The space's settings change after the review was prepared.
    store_another_key(&hub, &space, |settings| {
        settings.capacity.max_instances = Some(9);
    })
    .await;
    let error = hub
        .deployer
        .activate_version_shown(
            space.id,
            hub.user,
            v1.id,
            Some(v2.id),
            false,
            Some(shown.revision),
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ReviewObjectChanged);
    let now = hub.reload(space.id).await;
    assert_eq!(now.active_version_id, Some(v2.id));
    // Kept settings are not stopped by it, and are the space's own at the end.
    let before = now.settings.clone();
    assert_eq!(before.capacity.max_instances, Some(9));
    let change = hub
        .deployer
        .activate_version_shown(
            space.id,
            hub.user,
            v1.id,
            Some(v2.id),
            true,
            None,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(v1.id));
    assert_eq!(stored.settings, before);
    assert_ne!(stored.settings, v1.settings);
}

/// A rollback whose version is deleted after it was asked for, as the
/// retention of versions may delete it meanwhile: the change fails as a
/// request for a version the space does not keep, and the active version
/// stays and serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_to_a_version_deleted_meanwhile_answers_not_found() {
    let hub = Hub::new().await;
    if hub.sqlite_only("a_rollback_to_a_version_deleted_meanwhile_answers_not_found") {
        return;
    }
    let (space, v1) = deployed(&hub, "").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, "# two\n"))
        .await;
    let v2 = hub.active_version(space.id).await;
    // Version 1 goes as soon as the change starts to apply.
    hub.on_the_database(&format!(
        "CREATE TRIGGER gone_meanwhile AFTER UPDATE ON changes WHEN NEW.state = 'applying'
         BEGIN
            UPDATE deployments SET version_id = NULL WHERE version_id = '{v1}';
            DELETE FROM versions WHERE id = '{v1}';
         END",
        v1 = v1.id
    ))
    .await;
    let change = hub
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
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::RequestNotFound));
    let error = hub.deployer.change_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::RequestNotFound);
    assert!(
        error
            .message
            .contains("space `sales` has no version 1 any more"),
        "{}",
        error.message
    );
    assert_eq!(hub.store.version(v1.id).await.unwrap(), None);
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(v2.id));
    hub.assert_serving(space.id, &v2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_replaces_the_instances_with_fresh_ones_of_the_same_spec() {
    let hub = Hub::new().await;
    let (space, version) = deployed(&hub, "").await;
    let first = only_ready(&hub, &space);
    let change = hub.deployer.restart(space.id, hub.user).await.unwrap();
    assert_eq!(change.kind, ChangeKind::Restart);
    hub.succeeded(&change).await;
    let second = replaced(&hub, &space, &first).await;
    assert_eq!(hub.spec_of(&second).metadata.spec_hash, {
        let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
        wanted.spec_hash
    });
    hub.assert_serving(space.id, &version).await;
    assert_eq!(
        hub.events.kinds("change."),
        vec!["change.started", "change.succeeded"]
    );
    // The change is found again by its id, with nothing to report.
    let again = hub.deployer.wait_change(change.id).await.unwrap();
    assert_eq!(again.state, ChangeState::Succeeded);
    assert_eq!(hub.deployer.change_error(&again), None);
}

/// A `Placement` that holds the store's rule of the `wanted` number alone
/// (C99): a claim made with a number that is not the space's row's is
/// refused as stale, any other is given.
struct Numbered {
    store: std::sync::Arc<TestStore>,
}

impl openseat_types::ports::Placement for Numbered {
    fn claim<'a>(
        &'a self,
        space: openseat_types::id::SpaceId,
        _version: openseat_types::id::VersionId,
        wanted: i64,
        _limits: openseat_types::ports::PlaceLimits,
        _reason: openseat_types::ports::ClaimReason,
        _user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<openseat_types::ports::Claimed>,
    > {
        Box::pin(async move {
            let rows = self.store.wanted_of(&[space]).await?;
            let row = rows.first().map_or(wanted, |(_, number)| *number);
            Ok(if row == wanted {
                openseat_types::ports::Claimed::Yes
            } else {
                openseat_types::ports::Claimed::Stale { wanted: row }
            })
        })
    }

    fn give_back<'a>(
        &'a self,
        _space: openseat_types::id::SpaceId,
        _version: openseat_types::id::VersionId,
        _wanted: i64,
        _user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shrink<'a>(
        &'a self,
        _space: openseat_types::id::SpaceId,
        _version: openseat_types::id::VersionId,
        _wanted: i64,
        _min: u32,
        _user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<bool>> {
        Box::pin(async { Ok(true) })
    }

    fn restamp<'a>(
        &'a self,
        _space: openseat_types::id::SpaceId,
        _version: openseat_types::id::VersionId,
        _from: i64,
        _to: i64,
        _max: u32,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<openseat_types::ports::Restamped>,
    > {
        Box::pin(async { Ok(openseat_types::ports::Restamped::Moved { left: 0 }) })
    }

    fn declare<'a>(
        &'a self,
        _space: openseat_types::id::SpaceId,
        _wanted: i64,
        _min: u32,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn compare<'a>(
        &'a self,
        _running: &'a [openseat_types::ports::RunningPlaces],
        _: &'a openseat_types::ports::Unseen,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<Vec<openseat_types::ports::Dropped>>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// [C99, C144(2)] Where places are asked for among nodes, the activation
/// of a deployment raises the space's `wanted` number after its instance
/// was started with the number before, and the node's spec keeps the old
/// number until its poll moves it. A restart right after is not refused
/// as stale, which would end it as a host without room: its instance is
/// started from the spec built again from the database, with the
/// number the row has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_right_after_an_activation_claims_with_the_number_the_activation_wrote() {
    let hub = Hub::new().await;
    hub.dispatcher.place_with(
        std::sync::Arc::new(Numbered {
            store: std::sync::Arc::clone(&hub.store),
        }),
        std::sync::Arc::new(|_, _| {}),
    );
    hub.deployer.number_specs();
    let (space, version) = deployed(&hub, "").await;
    let first = only_ready(&hub, &space);
    // The node's spec has the number its instance was claimed with; the
    // activation moved the row's on.
    let row = hub.store.wanted_of(&[space.id]).await.unwrap()[0].1;
    let in_hand = hub.dispatcher.numbered_spaces();
    assert_eq!(in_hand.len(), 1, "{in_hand:?}");
    assert!(in_hand[0].1 < row, "{in_hand:?} against {row}");
    let change = hub.deployer.restart(space.id, hub.user).await.unwrap();
    hub.succeeded(&change).await;
    replaced(&hub, &space, &first).await;
    hub.assert_serving(space.id, &version).await;
    assert_eq!(hub.dispatcher.numbered_spaces(), vec![(space.id, row)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_waits_for_a_deployment_of_the_same_space() {
    let hub = Hub::new().await;
    let (space, _) = deployed(&hub, "").await;
    // A deployment whose instance is slow holds the space.
    hub.fake
        .push_behaviour(Behaviour::ReadyAfterProbes(1_000_000));
    let project = project("sales", "");
    let begun = hub
        .begin(space.id, &fastapi_files(&project, "# two\n"))
        .await;
    hub.until_state(begun.id, openseat_store::model::DeploymentState::Starting)
        .await;
    hub.until("the new instance to be started", || async {
        hub.starts() == 2
    })
    .await;
    let change = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "t", false)
        .await
        .unwrap();
    for _ in 0..20 {
        hub.breathe().await;
    }
    // It has not begun: the deployment is not disturbed.
    assert_eq!(
        hub.store.change(change.id).await.unwrap().unwrap().state,
        ChangeState::Pending
    );
    assert_eq!(hub.starts(), 2);
    hub.deployer.cancel_deployment(begun.id).await.unwrap();
    hub.finish(begun.id).await;
    hub.succeeded(&change).await;
    assert!(hub.store.secret(space.id, "TOKEN").await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_cut_off_by_a_hub_stop_is_marked_failed_at_the_next_start() {
    let hub = Hub::new().await;
    let (space, version) = deployed(&hub, "").await;
    hub.fake.push_behaviour(Behaviour::NeverReady);
    let change = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "t", false)
        .await
        .unwrap();
    hub.until("the change to begin", || async {
        hub.store.change(change.id).await.unwrap().unwrap().state == ChangeState::Applying
    })
    .await;

    let next = Hub::on(hub.host.clone(), config());
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.changes, 1);
    let ended = next.store.change(change.id).await.unwrap().unwrap();
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployInterrupted));
    // Only the code is left of a change another process ran.
    assert_eq!(
        next.deployer.change_error(&ended).unwrap().code,
        ErrorCode::DeployInterrupted
    );
    // The secret was never stored, so the next Hub wants what ran before.
    assert!(
        next.store
            .secret(space.id, "TOKEN")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        next.reload(space.id).await.active_version_id,
        Some(version.id)
    );
}

/// [5.2e2, C13, §7] A version the next release wrote, whose parameters
/// this release cannot read, is not the ground of a settings change: the
/// change is refused, the settings stay as they are and nothing restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_change_is_refused_while_the_active_version_is_not_understood() {
    let hub = Hub::new().await;
    let (space, version) = deployed(&hub, "[capacity]\nmax_instances = 2\n").await;
    let instance = only_ready(&hub, &space);
    let starts = hub.starts();
    hub.on_the_database(&format!(
        "UPDATE versions SET params = '{{\"p\":7}}' WHERE id = '{}'",
        version.id
    ))
    .await;
    let mut settings = hub.reload(space.id).await.settings;
    let before = settings.clone();
    settings.capacity.max_instances = Some(3);
    let revision = hub.reload(space.id).await.revision;
    let refused = hub
        .deployer
        .change_settings(space.id, hub.user, settings, Some(revision), false)
        .await
        .expect_err("the change is refused");
    assert_eq!(refused.code, ErrorCode::RequestInvalid, "{refused:?}");
    assert!(refused.message.contains("newer release"), "{refused:?}");
    let after = hub.reload(space.id).await;
    assert_eq!(after.settings, before);
    assert_eq!(after.revision, revision);
    assert_eq!(hub.starts(), starts);
    assert_eq!(only_ready(&hub, &space), instance);
}
