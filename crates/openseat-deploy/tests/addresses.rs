//! Addresses: aliases, the primary address and what an instance is told,
//! the content modes that serve spaces under a path, and the rules of one
//! instance per user that are checked when a space is deployed or changed.

mod common;

use common::*;
use openseat_content::{DefinitionSource, Limits, Registry};
use openseat_deploy::{AddressRule, DeployConfig, SettingsOutcome};
use openseat_dispatch::InstanceState;
use openseat_store::model::{ChangeKind, ChangeState, Space};
use openseat_store::repo::{AddressRepo, SpaceRepo};
use openseat_types::api::Phase;
use openseat_types::api::addresses::AddressKind;
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, SpaceName};
use openseat_types::project::Visibility;
use openseat_types::settings::Identity;

fn name(text: &str) -> SpaceName {
    text.parse().unwrap()
}

fn host_mode() -> DeployConfig {
    DeployConfig {
        address: AddressRule::Host {
            origin: "https://apps.example-apps.com".into(),
        },
        ..config()
    }
}

async fn deployed(hub: &Hub, space_name: &str) -> Space {
    let space = hub.space(space_name).await;
    let project = project(space_name, "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    space
}

fn only_ready(hub: &Hub, space: &Space) -> InstanceId {
    let ready = hub.instances(space.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1, "{ready:?}");
    ready[0].clone()
}

async fn replaced(hub: &Hub, space: &Space, old: &InstanceId) -> InstanceId {
    hub.until("the old instance to be replaced", || async {
        let ready = hub.instances(space.id, InstanceState::Ready);
        ready.len() == 1 && &ready[0] != old && hub.stops().contains(old)
    })
    .await;
    only_ready(hub, space)
}

async fn values(hub: &Hub, space: &Space) -> Vec<(String, AddressKind, bool)> {
    hub.deployer
        .addresses(space.id)
        .await
        .unwrap()
        .into_iter()
        .map(|a| (a.value.to_string(), a.kind, a.is_primary))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_has_the_address_of_its_name_and_aliases_can_be_added_and_removed() {
    let hub = Hub::new().await;
    let space = deployed(&hub, "sales").await;
    let first = only_ready(&hub, &space);
    assert_eq!(
        values(&hub, &space).await,
        [("sales".to_owned(), AddressKind::Generated, true)]
    );

    let alias = hub
        .deployer
        .add_alias(space.id, hub.user, &name("shop"))
        .await
        .unwrap();
    assert_eq!(alias.kind, AddressKind::Alias);
    assert!(!alias.is_primary);
    assert_eq!(
        hub.deployer.address_url(&alias),
        "https://shop.apps.example.com/"
    );
    assert_eq!(
        values(&hub, &space).await,
        [
            ("sales".to_owned(), AddressKind::Generated, true),
            ("shop".to_owned(), AddressKind::Alias, false),
        ]
    );
    let event = hub.events.last("space.address_added").unwrap();
    assert_eq!(event.detail["address"], "shop");
    // An alias changes nothing that runs: the primary address is as it was.
    hub.breathe().await;
    assert_eq!(only_ready(&hub, &space), first);
    assert!(hub.stops().is_empty());

    hub.deployer
        .remove_address(space.id, hub.user, "shop")
        .await
        .unwrap();
    assert_eq!(values(&hub, &space).await.len(), 1);
    assert!(hub.events.last("space.address_removed").is_some());
    assert_eq!(only_ready(&hub, &space), first);

    // What is not an alias of this space cannot be removed.
    let gone = hub
        .deployer
        .remove_address(space.id, hub.user, "shop")
        .await
        .unwrap_err();
    assert_eq!(gone.code, ErrorCode::RequestNotFound);
    let generated = hub
        .deployer
        .remove_address(space.id, hub.user, "sales")
        .await
        .unwrap_err();
    assert_eq!(generated.code, ErrorCode::RequestInvalid);
    assert!(generated.message.contains("cannot be removed"));
    assert_eq!(values(&hub, &space).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alias_that_is_another_space_s_name_or_alias_or_a_reserved_name_is_refused() {
    let hub = Hub::new().await;
    let sales = hub.space("sales").await;
    let other = hub.space("other").await;
    hub.deployer
        .add_alias(other.id, hub.user, &name("market"))
        .await
        .unwrap();

    for taken in ["other", "market", "sales"] {
        let error = hub
            .deployer
            .add_alias(sales.id, hub.user, &name(taken))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ConflictAddressTaken, "{taken}");
    }
    for reserved in ["www", "api", "admin", "hub", "s"] {
        let error = hub
            .deployer
            .add_alias(sales.id, hub.user, &name(reserved))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ConflictAddressTaken, "{reserved}");
        assert!(error.message.contains("reserved"), "{}", error.message);
    }
    // A name in the form of an encoded international name, which a
    // browser may show as other characters.
    for encoded in ["xn--80ak6aa92e", "ab--c"] {
        let error = hub
            .deployer
            .add_alias(sales.id, hub.user, &name(encoded))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestInvalid, "{encoded}");
    }
    // Two hyphens elsewhere are an ordinary name.
    hub.deployer
        .add_alias(sales.id, hub.user, &name("a--b"))
        .await
        .unwrap();
    assert_eq!(values(&hub, &sales).await.len(), 2);

    // A new space is refused such a name too; one that has it keeps it.
    let error = hub
        .deployer
        .ensure_space(&name("xn--new"), "fastapi", None, None, hub.user)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestInvalid);
    let mut old = hub.store.space(other.id).await.unwrap().unwrap();
    old.id = openseat_types::id::SpaceId::new();
    old.name = name("xn--old");
    hub.store.insert_space(&old).await.unwrap();
    let (kept, created) = hub
        .deployer
        .ensure_space(&name("xn--old"), &old.content_type, None, None, hub.user)
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(kept.id, old.id);

    // And a new space cannot take a name that is an alias.
    let error = hub
        .deployer
        .ensure_space(&name("market"), "fastapi", None, None, hub.user)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictNameTaken);
    assert_eq!(hub.store.space_by_name("market").await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_requests_for_one_alias_at_once_leave_it_with_one_space() {
    let hub = Hub::new().await;
    let mut spaces = Vec::new();
    for n in 0..8 {
        spaces.push(hub.space(&format!("space-{n}")).await);
    }
    let mut asks = Vec::new();
    for space in &spaces {
        let (deployer, id, user) = (hub.deployer.clone(), space.id, hub.user);
        asks.push(tokio::spawn(async move {
            deployer.add_alias(id, user, &name("shop")).await
        }));
    }
    let mut winners = Vec::new();
    for (ask, space) in asks.into_iter().zip(&spaces) {
        match ask.await.unwrap() {
            Ok(_) => winners.push(space.id),
            Err(error) => assert_eq!(error.code, ErrorCode::ConflictAddressTaken),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one space gets the alias");
    let holder = hub.store.address_by_value("shop").await.unwrap().unwrap();
    assert_eq!(holder.space_id, winners[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sixth_alias_is_refused_and_the_limit_is_the_operator_s() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    for n in 1..=5 {
        hub.deployer
            .add_alias(space.id, hub.user, &name(&format!("alias-{n}")))
            .await
            .unwrap();
    }
    let error = hub
        .deployer
        .add_alias(space.id, hub.user, &name("alias-6"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictAddressLimit);
    assert!(error.message.contains("limits.aliases_per_space"));
    assert_eq!(values(&hub, &space).await.len(), 6);
    // Removing one makes room for one.
    hub.deployer
        .remove_address(space.id, hub.user, "alias-3")
        .await
        .unwrap();
    hub.deployer
        .add_alias(space.id, hub.user, &name("alias-6"))
        .await
        .unwrap();

    let strict = Hub::with(DeployConfig {
        aliases_per_space: 0,
        ..config()
    })
    .await;
    let space = strict.space("sales").await;
    let error = strict
        .deployer
        .add_alias(space.id, strict.user, &name("shop"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictAddressLimit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_primary_address_is_what_a_new_instance_is_told_and_can_return_to_the_name() {
    let hub = Hub::new().await;
    let space = deployed(&hub, "sales").await;
    let first = only_ready(&hub, &space);
    assert_eq!(
        hub.spec_of(&first).env["OPENSEAT_URL"],
        "https://sales.apps.example.com/"
    );
    hub.deployer
        .add_alias(space.id, hub.user, &name("shop"))
        .await
        .unwrap();

    let change = hub
        .deployer
        .set_primary_address(space.id, hub.user, "shop")
        .await
        .unwrap();
    assert_eq!(change.kind, ChangeKind::Address);
    hub.succeeded(&change).await;
    // The instances were replaced by the usual sequence, and the new one
    // is told the alias.
    let second = replaced(&hub, &space, &first).await;
    let spec = hub.spec_of(&second);
    assert_eq!(spec.env["OPENSEAT_URL"], "https://shop.apps.example.com/");
    assert_eq!(spec.env["OPENSEAT_BASE_PATH"], "");
    assert_eq!(spec.env["OPENSEAT_SPACE"], "sales");
    assert_eq!(
        values(&hub, &space).await,
        [
            ("sales".to_owned(), AddressKind::Generated, false),
            ("shop".to_owned(), AddressKind::Alias, true),
        ]
    );
    // What the database says is what the dispatcher wants.
    let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    assert_eq!(
        hub.dispatcher.status(space.id).unwrap().spec_hash,
        Some(wanted.spec_hash)
    );

    // The primary address cannot be removed from under the instances.
    let error = hub
        .deployer
        .remove_address(space.id, hub.user, "shop")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestInvalid);
    assert!(error.message.contains("set-primary"), "{}", error.message);

    // Back to the address made from the name.
    let change = hub
        .deployer
        .set_primary_address(space.id, hub.user, "sales")
        .await
        .unwrap();
    hub.succeeded(&change).await;
    let third = replaced(&hub, &space, &second).await;
    assert_eq!(
        hub.spec_of(&third).env["OPENSEAT_URL"],
        "https://sales.apps.example.com/"
    );
    assert_eq!(
        values(&hub, &space).await[0],
        ("sales".to_owned(), AddressKind::Generated, true)
    );
    // Now the alias can go.
    hub.deployer
        .remove_address(space.id, hub.user, "shop")
        .await
        .unwrap();

    // An address the space does not have cannot be its primary one.
    let other = hub.space("other").await;
    for missing in ["shop", "other", "nothing"] {
        let error = hub
            .deployer
            .set_primary_address(space.id, hub.user, missing)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestNotFound, "{missing}");
    }
    let _ = other;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_primary_address_whose_instance_does_not_start_is_not_stored() {
    let hub = Hub::new().await;
    let space = deployed(&hub, "sales").await;
    let first = only_ready(&hub, &space);
    hub.deployer
        .add_alias(space.id, hub.user, &name("shop"))
        .await
        .unwrap();

    hub.fake
        .push_behaviour(openseat_exec::fake::Behaviour::ExitsAtStart { code: 3 });
    let change = hub
        .deployer
        .set_primary_address(space.id, hub.user, "shop")
        .await
        .unwrap();
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    // The address the running instance was told is still the primary one.
    assert_eq!(
        values(&hub, &space).await,
        [
            ("sales".to_owned(), AddressKind::Generated, true),
            ("shop".to_owned(), AddressKind::Alias, false),
        ]
    );
    assert_eq!(only_ready(&hub, &space), first);
    assert_eq!(
        hub.spec_of(&first).env["OPENSEAT_URL"],
        "https://sales.apps.example.com/"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_is_not_deployed_takes_a_new_primary_address_at_once() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.deployer
        .add_alias(space.id, hub.user, &name("shop"))
        .await
        .unwrap();
    let change = hub
        .deployer
        .set_primary_address(space.id, hub.user, "shop")
        .await
        .unwrap();
    hub.succeeded(&change).await;
    assert!(values(&hub, &space).await[1].2);
    // The first deployment starts with it.
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    assert_eq!(
        hub.spec_of(&only_ready(&hub, &space)).env["OPENSEAT_URL"],
        "https://shop.apps.example.com/"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_host_mode_an_instance_is_told_the_prefix_of_its_primary_address() {
    let hub = Hub::with(host_mode()).await;
    let space = deployed(&hub, "sales").await;
    let first = only_ready(&hub, &space);
    let spec = hub.spec_of(&first);
    assert_eq!(
        spec.env["OPENSEAT_URL"],
        "https://apps.example-apps.com/s/sales/"
    );
    assert_eq!(spec.env["OPENSEAT_BASE_PATH"], "/s/sales");
    // `{base_path}` in the type's command.
    let at = spec
        .command
        .iter()
        .position(|a| a == "--root-path")
        .unwrap();
    assert_eq!(spec.command[at + 1], "/s/sales");

    // An alias is directly under the root of the content host.
    let alias = hub
        .deployer
        .add_alias(space.id, hub.user, &name("shop"))
        .await
        .unwrap();
    assert_eq!(
        hub.deployer.address_url(&alias),
        "https://apps.example-apps.com/shop/"
    );
    let change = hub
        .deployer
        .set_primary_address(space.id, hub.user, "shop")
        .await
        .unwrap();
    hub.succeeded(&change).await;
    let second = replaced(&hub, &space, &first).await;
    let spec = hub.spec_of(&second);
    assert_eq!(
        spec.env["OPENSEAT_URL"],
        "https://apps.example-apps.com/shop/"
    );
    assert_eq!(spec.env["OPENSEAT_BASE_PATH"], "/shop");
    let at = spec
        .command
        .iter()
        .position(|a| a == "--root-path")
        .unwrap();
    assert_eq!(spec.command[at + 1], "/shop");
}

/// A type like `fastapi` that says it cannot run under a path prefix.
fn rooted_type() -> Registry {
    let text = include_str!("../../openseat-content/builtin/fastapi.star")
        .replace("name = \"fastapi\"", "name = \"rooted\"")
        .replace(
            "routing(websocket = True)",
            "routing(websocket = True, path_prefix = False)",
        );
    assert!(text.contains("path_prefix = False"));
    Registry::load(
        &[DefinitionSource::new("rooted.star", text)],
        Limits::default(),
    )
    .unwrap()
}

async fn deploy_rooted(config: DeployConfig) -> (Hub, openseat_store::model::Deployment) {
    let hub = Hub::with_types(config, rooted_type()).await;
    let space = hub
        .deployer
        .ensure_space(&name("sales"), "rooted", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = project("sales", "").replace("\"fastapi\"", "\"rooted\"");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    (hub, ended)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_type_that_cannot_run_under_a_prefix_is_refused_where_spaces_are_served_under_one() {
    let same_origin = DeployConfig {
        address: AddressRule::SameOrigin {
            origin: "http://localhost:8080".into(),
        },
        ..config()
    };
    for config in [host_mode(), same_origin] {
        let (hub, ended) = deploy_rooted(config).await;
        let error = hub
            .assert_failed(&ended, ErrorCode::PlanModeUnsupported, Phase::Plan)
            .await;
        assert!(error.message.contains("rooted"), "{}", error.message);
        assert!(error.message.contains("subdomain"), "{}", error.message);
        // Nothing was started for it.
        assert_eq!(hub.starts(), 0);
    }
    // With a host name of its own the same type deploys.
    let (_hub, ended) = deploy_rooted(config()).await;
    assert_eq!(
        ended.state,
        openseat_store::model::DeploymentState::Succeeded
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_instance_per_user_is_refused_on_a_public_space_and_with_instances_kept_ahead() {
    let hub = Hub::new().await;
    let space = deployed(&hub, "sales").await;
    let stored = hub.reload(space.id).await;
    let per_user = |change: fn(&mut openseat_types::settings::SpaceSettings)| {
        let mut settings = stored.settings.clone();
        settings.session.identity = Some(Identity::Start);
        change(&mut settings);
        settings
    };

    // An instance cannot be started before its user arrives.
    for (settings, word) in [
        (
            per_user(|s| s.capacity.min_instances = Some(1)),
            "min_instances",
        ),
        (
            per_user(|s| s.capacity.spare_slots = Some(1)),
            "spare_slots",
        ),
    ] {
        let error = hub
            .deployer
            .change_settings(space.id, hub.user, settings, None, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::SettingsInvalid);
        assert!(error.message.contains(word), "{}", error.message);
    }

    // A private space takes the setting; it is a change to follow.
    let outcome = hub
        .deployer
        .change_settings(space.id, hub.user, per_user(|_| {}), None, false)
        .await
        .unwrap();
    let SettingsOutcome::Change(change) = outcome else {
        panic!("the identity mode is part of the spec: {outcome:?}");
    };
    hub.succeeded(&change).await;
    // Such a space cannot be made public.
    let error = hub
        .deployer
        .check_visibility(space.id, Visibility::Public)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::SettingsInvalid);
    assert!(error.message.contains("public"), "{}", error.message);
    for fine in [Visibility::Private, Visibility::AllUsers] {
        hub.deployer.check_visibility(space.id, fine).await.unwrap();
    }

    // A public space refuses the setting, before and after it is deployed.
    for deploy_first in [true, false] {
        let space_name = format!("open-{deploy_first}");
        let space = hub
            .deployer
            .ensure_space(
                &name(&space_name),
                "fastapi",
                None,
                Some(Visibility::Public),
                hub.user,
            )
            .await
            .unwrap()
            .0;
        if deploy_first {
            let project = project(&space_name, "");
            hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
                .await;
        }
        let mut settings = hub.reload(space.id).await.settings;
        settings.session.identity = Some(Identity::Start);
        let error = hub
            .deployer
            .change_settings(space.id, hub.user, settings, None, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::SettingsInvalid, "{space_name}");
        assert!(error.message.contains("public"), "{}", error.message);
        hub.deployer
            .check_visibility(space.id, Visibility::Public)
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_file_cannot_ask_for_one_instance_per_user_on_a_public_space() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let asks = "[access]\nvisibility = \"public\"\n\n[session]\nidentity = \"start\"\n";
    let project = project("sales", asks);
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::PlanInvalidProjectFile, Phase::Plan)
        .await;
    assert!(error.message.contains("public"), "{}", error.message);

    // With sign-in required the same project deploys.
    let project = project_file("sales", "[session]\nidentity = \"start\"\n");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    // Nothing runs until a user arrives.
    assert!(hub.instances(space.id, InstanceState::Ready).is_empty());
}

fn project_file(space: &str, more: &str) -> String {
    project(space, more)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_instance_per_user_is_refused_on_a_script_or_a_document() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&name("nightly"), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = |more: &str| {
        format!(
            "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n\n{more}"
        )
    };

    // In the project file of the first deployment.
    let asks = project("[session]\nidentity = \"start\"\n");
    let begun = hub
        .begin(
            space.id,
            &[("openseat.toml", &asks), ("main.sh", "echo hello\n")],
        )
        .await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::PlanInvalidProjectFile, Phase::Plan)
        .await;
    assert!(error.message.contains("identity"), "{}", error.message);

    // And as a setting of a deployed job.
    let plain = project("");
    hub.deploy(
        space.id,
        &[("openseat.toml", &plain), ("main.sh", "echo hello\n")],
    )
    .await;
    let mut settings = hub.reload(space.id).await.settings;
    settings.session.identity = Some(Identity::Start);
    let error = hub
        .deployer
        .change_settings(space.id, hub.user, settings, None, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::SettingsInvalid);
    assert!(error.message.contains("no user"), "{}", error.message);
    assert_eq!(hub.reload(space.id).await.settings.session.identity, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_custom_domain_is_counted_apart_and_can_become_the_primary_address() {
    let hub = Hub::with(host_mode()).await;
    let space = deployed(&hub, "sales").await;
    let first = only_ready(&hub, &space);
    let domain = |text: &str| -> openseat_types::domain::DomainName { text.parse().unwrap() };

    let (added, change) = hub
        .deployer
        .add_domain(space.id, hub.user, &domain("sales.example.org"), true)
        .await
        .unwrap();
    assert_eq!(added.kind, AddressKind::Domain);
    assert_eq!(
        hub.deployer.address_url(&added),
        "https://sales.example.org/"
    );
    let event = hub.events.last("space.address_added").unwrap();
    assert_eq!(event.detail["address"], "sales.example.org");
    assert_eq!(event.detail["kind"], "domain");
    // Made primary by the usual sequence: the new instance is told the
    // domain, at its root.
    let change = change.expect("the domain is made primary");
    hub.succeeded(&change).await;
    let second = replaced(&hub, &space, &first).await;
    let spec = hub.spec_of(&second);
    assert_eq!(spec.env["OPENSEAT_URL"], "https://sales.example.org/");
    assert_eq!(spec.env["OPENSEAT_BASE_PATH"], "");

    // Without it, a further domain changes nothing that runs.
    let (_, none) = hub
        .deployer
        .add_domain(space.id, hub.user, &domain("b.example.org"), false)
        .await
        .unwrap();
    assert!(none.is_none());
    hub.deployer
        .add_domain(space.id, hub.user, &domain("c.example.org"), false)
        .await
        .unwrap();
    // The limit counts domains, not aliases.
    let error = hub
        .deployer
        .add_domain(space.id, hub.user, &domain("d.example.org"), false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictAddressLimit);
    assert!(error.message.contains("limits.domains_per_space"));
    hub.deployer
        .add_alias(space.id, hub.user, &name("shop"))
        .await
        .unwrap();
    // A name of another space is taken.
    let other = hub.space("other").await;
    let error = hub
        .deployer
        .add_domain(other.id, hub.user, &domain("b.example.org"), false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictAddressTaken);

    // The primary domain is not removed; another is, with an event that
    // names its kind.
    let error = hub
        .deployer
        .remove_address(space.id, hub.user, "sales.example.org")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestInvalid);
    hub.deployer
        .remove_address(space.id, hub.user, "c.example.org")
        .await
        .unwrap();
    let event = hub.events.last("space.address_removed").unwrap();
    assert_eq!(event.detail["address"], "c.example.org");
    assert_eq!(event.detail["kind"], "domain");
    assert_eq!(event.actor_id, Some(hub.user));
}
