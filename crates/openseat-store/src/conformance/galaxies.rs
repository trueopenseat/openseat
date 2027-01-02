//! The schema of galaxies (§11 of the design of galaxies): the upgrade to
//! it, what the store reads of a galaxy's rows, and that it writes nothing
//! of a space whose owner it does not know; the galaxies, their members and
//! their roles; and the spaces that a galaxy owns, their moves and offers.
//!
//! The cases write rows by raw SQL, so they take a [`HubStore`] and need
//! the feature `testing`.

use super::integrations::{attachment_of, connection, grant_of, integration};
pub use super::move_events;
use super::{
    T0, alias, bundle, deployment, domain, galaxy, galaxy_member, group, member_revision, space,
    token, user, version,
};
use crate::HubStore;
use crate::model::{
    AccessRule, Approved, BOUND_NOT_WRITTEN, CHANGE_RUNS_AT_MOST_MS, ChangeKind, ChangeState,
    External, ForeignBundle, Galaxy, GalaxyMember, Grant, HookRotation, Integration, Millis,
    MoveTo, MovedSpace, NotifyCaps, NotifyWait, OFFER_LASTS_MS, Output, Owner, Principal,
    RolePerms, RoleRow, RoleUse, SecretChange, Space, SpaceHook, SpaceKind, SpaceOffer, SpaceRole,
    User, Version, note_unknown_owner,
};
use crate::repo::*;
use crate::testing_galaxies::{self, OwnerKindAt, UNKNOWN_KIND};
use crate::testing_roles;
use openseat_types::api::galaxies::GalaxyCounts;
use openseat_types::api::hooks::NotifySuspended;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::event::Event;
use openseat_types::id::{EventId, ForeignBundleId, GalaxyId, NodeId, SpaceId, UserId, VolumeId};
use openseat_types::permissions::{Perm, PermSet, RoleKind};
use openseat_types::project::Visibility;
use sqlx::error::ErrorKind;

const ELSEWHERE: StoreError = StoreError::SpaceElsewhere;

fn rule(space: &Space, principal: Principal, role: SpaceRole) -> AccessRule {
    AccessRule {
        created_at: T0,
        space_id: space.id,
        principal,
        role,
        galaxy_bound: false,
    }
}

/// A space with something in every table a write of it reaches.
struct Full {
    space: Space,
    owner: User,
    version: Version,
    output: Output,
    integration: Integration,
    /// Its push hook.
    hook: SpaceHook,
}

/// `ada` owns the space `name`, a job with one version and one output that
/// is not published. An integration is attached for the viewers, and
/// connected by `ada`.
async fn full(store: &HubStore, owner: &User, name: &str) -> Full {
    let mut made = space(name, owner);
    made.kind = SpaceKind::Job;
    made.content_type = "quarto".to_owned();
    store.insert_space(&made).await.unwrap();
    let files = bundle(&made, &format!("sha256:{name}"));
    store.insert_bundle(&files).await.unwrap();
    let mut first = version(&files);
    first.plan = super::runs::job_plan();
    let version = store.insert_version(&first).await.unwrap();
    let run = super::runs::run(&version, owner);
    store.insert_run(&run).await.unwrap();
    let output = super::runs::output(&run);
    store.insert_output(&output).await.unwrap();
    let service = integration(&format!("{name}-git"));
    store.insert_integration(&service).await.unwrap();
    store
        .put_connection(&connection(owner, &service))
        .await
        .unwrap();
    store
        .put_attachment(
            &attachment_of(&made, &service, AttachedAs::Viewer, owner),
            made.owner,
        )
        .await
        .unwrap();
    store
        .put_grant(&grant_of(owner, &made, &service))
        .await
        .unwrap();
    store
        .put_access_rule(&rule(&made, Principal::User(owner.id), SpaceRole::Viewer))
        .await
        .unwrap();
    store
        .change_secret(made.id, &secret(), T0 + 1)
        .await
        .unwrap();
    store
        .record_space_backend(made.id, "containers")
        .await
        .unwrap();
    store
        .put_notify(&super::notify::notify_of(&made, owner), 0, NotifyWait::Keep)
        .await
        .unwrap();
    let mut source = super::hooks::source_of(made.id, &service, owner);
    source.follow = false;
    store.put_source(&source).await.unwrap();
    let hook = super::hooks::git_hook(made.id, owner, "push");
    store.insert_hook(&hook, 10).await.unwrap();
    store
        .insert_address(&alias(&made, &format!("{name}-alias")), 10)
        .await
        .unwrap();
    Full {
        space: store.space(made.id).await.unwrap().unwrap(),
        owner: owner.clone(),
        version,
        output,
        integration: service,
        hook,
    }
}

fn secret() -> SecretChange {
    SecretChange::Set {
        name: "TOKEN".to_owned(),
        key_id: "k1".to_owned(),
        ciphertext: vec![1, 2, 3],
    }
}

/// Everything the writes below could change of a space, as text.
async fn everything(store: &HubStore, of: &Full) -> String {
    let id = of.space.id;
    let mut grants = store.grants_of_user(of.owner.id).await.unwrap();
    grants.retain(|grant| grant.space_id == id);
    format!(
        "{:#?}",
        (
            store.space(id).await.unwrap(),
            store.list_access_rules(id).await.unwrap(),
            (
                store.list_secrets(id).await.unwrap(),
                store.generated_values(id).await.unwrap(),
                store.cargo_cache_generation(id).await.unwrap(),
            ),
            store.space_hub(id).await.unwrap(),
            store.attachments(id).await.unwrap(),
            grants,
            store.addresses_of_space(id).await.unwrap(),
            store.source(id).await.unwrap(),
            store.notify(id).await.unwrap(),
            (
                store.mail_settings(id).await.unwrap(),
                store.hooks_of_space(id).await.unwrap(),
                store.list_foreign_bundles().await.unwrap(),
                store.list_bundles(id).await.unwrap(),
                store.space_schedules(id).await.unwrap(),
                store.list_versions(id).await.unwrap(),
                store.list_deployments(id, None, 10).await.unwrap(),
                store.list_outputs(id).await.unwrap(),
                store.current_output(id, "").await.unwrap(),
                store.wanted_of(&[id]).await.unwrap(),
            ),
        )
    )
}

/// The refusal of a write, if it was refused.
fn refusal<T>(answer: StoreResult<T>) -> Option<StoreError> {
    answer.err()
}

/// Every write that refuses a space whose owner this release does not know,
/// called on `of` as a caller that takes `owner` for its owner would: the
/// store decides by the row. The deletions come last.
async fn every_write(
    store: &HubStore,
    of: &Full,
    owner: Owner,
) -> Vec<(&'static str, Option<StoreError>)> {
    let id = of.space.id;
    let ada = &of.owner;
    // As the caller knows it, at the revision it has now.
    let fresh = || async {
        let mut now = store.space(id).await.unwrap().unwrap();
        now.owner = owner;
        now.updated_at = T0 + 50;
        now
    };
    let to_ada = rule(&of.space, Principal::User(ada.id), SpaceRole::Collaborator);
    let mut done = Vec::new();
    macro_rules! write {
        ($name:literal, $call:expr) => {
            done.push(($name, refusal($call.await)))
        };
    }
    let mut now = fresh().await;
    now.title = Some("Changed".to_owned());
    write!("update_space", store.update_space(&now));
    write!(
        "write_access",
        store.write_access(&fresh().await, std::slice::from_ref(&to_ada), &[])
    );
    write!(
        "replace_access_rules",
        store.replace_access_rules(id, std::slice::from_ref(&to_ada))
    );
    write!("put_access_rule", store.put_access_rule(&to_ada));
    write!(
        "delete_access_rule",
        store.delete_access_rule(id, Principal::User(ada.id))
    );
    write!("change_secret", store.change_secret(id, &secret(), T0 + 2));
    write!(
        "change_secret_if",
        store.change_secret_if(id, &secret(), true, T0 + 2)
    );
    write!("change_secrets", store.change_secrets(id, &[], T0 + 2));
    write!(
        "insert_generated_value_if_absent",
        store.insert_generated_value_if_absent(&super::generated::generated(id, "MADE", b"x"))
    );
    write!(
        "next_cargo_cache_generation",
        store.next_cargo_cache_generation(id)
    );
    // The space's title, settings and access of its own.
    let mut now = fresh().await;
    now.title = Some("Changed again".to_owned());
    write!(
        "update_title_settings_and_self_access",
        store.update_title_settings_and_self_access(&now, Some(true))
    );
    write!("set_self_access", store.set_self_access(id, true, T0 + 3));
    let approved = Approved {
        settings: Some("digest".to_owned()),
        by: Some(ada.id),
        ..Approved::default()
    };
    write!("set_approved", store.set_approved(id, &approved, T0 + 3));
    write!(
        "put_grant",
        store.put_grant(&Grant {
            // A galaxy that raw SQL made is at control revision 1.
            control_revision: matches!(owner, Owner::Galaxy(_)).then_some(1),
            owner,
            ..grant_of(ada, &of.space, &of.integration)
        })
    );
    write!(
        "put_attachment",
        store.put_attachment(
            &attachment_of(&of.space, &of.integration, AttachedAs::Owner, ada),
            owner
        )
    );
    write!(
        "delete_attachment",
        store.delete_attachment(id, of.integration.id, owner)
    );
    write!("owner_changed", store.owner_changed(id));
    // Its backend.
    write!(
        "record_space_backend",
        store.record_space_backend(id, "containers")
    );
    write!(
        "set_space_backend",
        store.set_space_backend(id, "containers", "other")
    );
    write!(
        "update_space_moved",
        store.update_space_moved(&fresh().await, "other", "containers")
    );
    // Its mounts: of a volume that is not there, which is asked after the
    // space.
    let mount = super::volumes::mount(VolumeId::new(), id, true);
    let is = fresh().await.revision;
    write!("put_mount", store.put_mount(&mount, is));
    write!(
        "delete_mount",
        store.delete_mount(mount.volume_id, id, is, T0 + 3)
    );
    // Its version and its output.
    let mut now = fresh().await;
    now.active_version_id = Some(of.version.id);
    write!(
        "activate_job_version",
        store.activate_job_version(&now, None)
    );
    let mut now = fresh().await;
    now.active_version_id = Some(of.version.id);
    write!(
        "activate_job_version_with",
        store.activate_job_version_with(&now, None, &[])
    );
    write!("publish_output", store.publish_output(of.output.id, T0 + 4));
    write!(
        "publish_output_as",
        store.publish_output_as(of.output.id, &NodeId("node-1".to_owned()), T0 + 4)
    );
    let files = bundle(&of.space, &format!("sha256:2-{}", of.space.name));
    write!("insert_bundle", store.insert_bundle(&files));
    write!("insert_version", store.insert_version(&version(&files)));
    write!("lock_space", store.lock_space(&deployment(&files, ada)));
    write!(
        "insert_change",
        store.insert_change(&super::change(&of.space, ada, ChangeKind::Settings))
    );
    write!(
        "put_foreign_bundle",
        store.put_foreign_bundle(
            &ForeignBundle {
                id: ForeignBundleId::new(),
                created_at: T0,
                space_id: id,
                format: "tar.gz".to_owned(),
                size: 10,
                uploaded_by: ada.id,
                expires_at: T0 + 1000,
            },
            &[],
            5
        )
    );
    // Its addresses, source, hooks, schedule, mail and notification.
    let value = format!("{}-second", of.space.name);
    write!(
        "insert_address",
        store.insert_address(&alias(&of.space, &value), 10)
    );
    let first = format!("{}-alias", of.space.name);
    write!(
        "set_primary_address",
        store.set_primary_address(id, &first, T0 + 5)
    );
    write!("delete_address", store.delete_address(id, &first, T0 + 5));
    let mut source = super::hooks::source_of(id, &of.integration, ada);
    source.follow = false;
    write!("put_source", store.put_source(&source));
    write!("request_poll", store.request_poll(id, T0 + 5));
    write!("delete_source", store.delete_source(id));
    write!(
        "insert_hook",
        store.insert_hook(
            &super::hooks::run_hook(id, ada, "nightly", &format!("hash-{}", of.space.name)),
            10
        )
    );
    // These name the hook alone: the store reads whose it is.
    let rotation = HookRotation {
        created_by: ada.id,
        secret_hash: None,
        secret_key_id: Some("k2".to_owned()),
        secret_ciphertext: Some(vec![4, 5, 6]),
        expires_at: None,
    };
    let hook = of.hook.id;
    write!("rotate_hook", store.rotate_hook(hook, &rotation));
    write!("count_hook_call", store.count_hook_call(hook, T0, 5));
    write!("delete_hook", store.delete_hook(hook));
    write!(
        "set_schedule_paused",
        store.set_schedule_paused(id, "", true, T0 + 5)
    );
    write!(
        "put_mail_settings",
        store.put_mail_settings(&super::mail::settings(id, ada.id, &["owner"], &[]), 0)
    );
    let mut notify = super::notify::notify_of(&of.space, ada);
    notify.owner = owner;
    write!("put_notify", store.put_notify(&notify, 1, NotifyWait::Keep));
    write!(
        "enqueue_notify_test",
        store.enqueue_notify_test(id, &super::notify::facts(NotifyCaps::STANDARD), T0 + 5)
    );
    write!("clear_notify", store.clear_notify(id, None));
    // Its end. A deletion refused leaves the next one something to refuse;
    // on a personal space the later ones find it gone.
    let revision = fresh().await.revision;
    write!("delete_space", store.delete_space(id, revision));
    write!(
        "delete_space_cascade",
        store.delete_space_cascade(id, revision)
    );
    write!(
        "delete_space_leaving",
        store.delete_space_leaving(id, revision, &[], &deleted(&of.space))
    );
    done
}

fn deleted(space: &Space) -> Event {
    Event {
        id: EventId::new(),
        created_at: T0,
        space_id: Some(space.id),
        actor_id: None,
        kind: "space.deleted".to_owned(),
        reason: None,
        detail: serde_json::json!({}),
        source_addr: None,
    }
}

/// A grant of `viewer` for the space, whose owner is the space's own.
fn grant_as_stored(viewer: &User, space: &Space, integration: &Integration) -> Grant {
    Grant {
        control_revision: Some(4),
        ..grant_of(viewer, space, integration)
    }
}

/// What is stored of galaxies reads as itself or as unknown, never as a
/// corrupt row.
pub async fn the_newer_schema_is_read_and_never_corrupt(store: &HubStore) {
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    store.add_group_member(team.id, bob.id, T0).await.unwrap();
    let ingest = full(store, &ada, "ingest").await;
    let sales = full(store, &ada, "sales").await;
    let id = ingest.space.id;
    for principal in [Principal::User(bob.id), Principal::Group(team.id)] {
        store
            .put_access_rule(&rule(&ingest.space, principal, SpaceRole::Collaborator))
            .await
            .unwrap();
    }

    let analytics = GalaxyId::new();
    testing_galaxies::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    testing_galaxies::give_to_galaxy(store, id, analytics)
        .await
        .unwrap();
    testing_galaxies::bind_rule(store, id, Principal::User(bob.id))
        .await
        .unwrap();
    testing_roles::insert_raw_role(
        store,
        "galaxy",
        "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a71",
        "steward",
        "galaxy.open",
    )
    .await
    .unwrap();

    // The space, on each way to it; all else of it is as it was.
    let read = store.space(id).await.unwrap().unwrap();
    assert_eq!(
        read,
        Space {
            owner: Owner::Galaxy(analytics),
            ..ingest.space.clone()
        }
    );
    assert_eq!(
        store.space_by_name("ingest").await.unwrap(),
        Some(read.clone())
    );
    assert_eq!(
        store.list_spaces().await.unwrap(),
        [read.clone(), sales.space.clone()]
    );
    assert_eq!(
        store.galaxy_name(analytics).await.unwrap().as_deref(),
        Some("analytics")
    );
    assert_eq!(store.galaxy_name(GalaxyId::new()).await.unwrap(), None);

    // The one bound rule keeps its mark, by space and by user.
    let bound = |rules: Vec<AccessRule>| {
        rules
            .into_iter()
            .filter(|r| r.space_id == id)
            .map(|r| (r.principal, r.galaxy_bound))
            .collect::<Vec<_>>()
    };
    let rules = bound(store.list_access_rules(id).await.unwrap());
    assert_eq!(rules.len(), 3);
    for (principal, is_bound) in rules {
        assert_eq!(is_bound, principal == Principal::User(bob.id));
    }
    assert_eq!(
        bound(store.list_access_rules_of_user(bob.id).await.unwrap()),
        [
            (Principal::User(bob.id), true),
            (Principal::Group(team.id), false)
        ]
    );

    // A grant whose owner is its space's own, for a galaxy and for an owner
    // that is unknown. A5 tests a consent with these.
    let given = grant_as_stored(&bob, &read, &ingest.integration);
    testing_galaxies::insert_grant(store, &given).await.unwrap();
    let stored = store
        .grant(bob.id, id, ingest.integration.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, given);
    assert_eq!(stored.owner, read.owner);
    assert_eq!(stored.owner, Owner::Galaxy(analytics));
    assert_eq!(stored.control_revision, Some(4));
    testing_galaxies::write_owner_kind(store, OwnerKindAt::Grant(given.id), UNKNOWN_KIND)
        .await
        .unwrap();
    assert_eq!(
        store.grant_by_id(given.id).await.unwrap().unwrap().owner,
        Owner::Unknown
    );
    assert_eq!(
        store.grants_of_user(bob.id).await.unwrap()[0].owner,
        Owner::Unknown
    );
    // Grants of before are an account's.
    assert_eq!(
        store.grants_of_user(ada.id).await.unwrap()[0].owner,
        Owner::User(ada.id)
    );

    // The notification.
    let kinds = [
        ("user", Owner::User(ada.id)),
        (
            "galaxy",
            Owner::Galaxy(GalaxyId::from_uuid(ada.id.as_uuid())),
        ),
        (UNKNOWN_KIND, Owner::Unknown),
    ];
    for (kind, owner) in kinds {
        testing_galaxies::write_owner_kind(store, OwnerKindAt::Notify(id), kind)
            .await
            .unwrap();
        assert_eq!(store.notify(id).await.unwrap().unwrap().owner, owner);
    }
    assert_eq!(store.sealed_notifications().await.unwrap().len(), 2);

    // The roles are the ten that are seeded, and the one made above.
    assert_eq!(store.list_roles().await.unwrap().len(), 11);
}

/// A space with both owners or with none is `Unknown`, and the list with it
/// still reads. It is said once per space in a process.
pub async fn an_owner_of_both_kinds_or_none_is_unknown(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let service = integration("github");
    store.insert_integration(&service).await.unwrap();
    let analytics = GalaxyId::new();
    testing_galaxies::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    let (both, none, plain) = (
        space("both", &ada),
        space("none", &ada),
        space("plain", &ada),
    );
    for s in [&both, &none, &plain] {
        store.insert_space(s).await.unwrap();
    }
    testing_galaxies::write_owners(store, both.id, Some(ada.id), Some(analytics))
        .await
        .unwrap();
    testing_galaxies::write_owners(store, none.id, None, None)
        .await
        .unwrap();
    let owners: Vec<Owner> = store
        .list_spaces()
        .await
        .unwrap()
        .iter()
        .map(|s| s.owner)
        .collect();
    assert_eq!(
        owners,
        [Owner::Unknown, Owner::Unknown, Owner::User(ada.id)]
    );
    for s in [&both, &none] {
        let read = store.space(s.id).await.unwrap().unwrap();
        assert_eq!(read.owner, Owner::Unknown);
        // Noted by the read: the second note says it was seen already.
        assert!(!note_unknown_owner(s.id));
        assert_eq!(store.set_self_access(s.id, true, T0).await, Err(ELSEWHERE));
        assert_eq!(store.update_space(s).await, Err(ELSEWHERE));
        // A grant can be stored whose owner is this space's.
        let given = grant_as_stored(&ada, &read, &service);
        testing_galaxies::insert_grant(store, &given).await.unwrap();
        let stored = store.grant_by_id(given.id).await.unwrap().unwrap();
        assert_eq!(stored, given);
        assert_eq!(stored.owner, read.owner);
    }
    // Personal again.
    testing_galaxies::write_owners(store, both.id, Some(ada.id), None)
        .await
        .unwrap();
    assert_eq!(store.space(both.id).await.unwrap(), Some(both));
}

/// Where no galaxy was made every owner is an account, no rule is bound, and
/// no galaxy has a name.
pub async fn a_database_without_galaxies_reads_as_before(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = full(store, &ada, "sales").await;
    assert_eq!(sales.space.owner, Owner::User(ada.id));
    assert_eq!(
        store.list_access_rules(sales.space.id).await.unwrap(),
        [rule(
            &sales.space,
            Principal::User(ada.id),
            SpaceRole::Viewer
        )]
    );
    let grant = &store.grants_of_user(ada.id).await.unwrap()[0];
    assert_eq!(
        (grant.owner, grant.control_revision),
        (Owner::User(ada.id), None)
    );
    let notify = store.notify(sales.space.id).await.unwrap().unwrap();
    assert_eq!(notify.owner, Owner::User(ada.id));
    assert_eq!(store.galaxy_name(GalaxyId::new()).await.unwrap(), None);
}

/// A handle that read before the schema changed reads and writes after it:
/// the statements its connections keep are not in the way.
pub async fn a_handle_open_before_the_change_reads_after_it(store: &HubStore) {
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let ingest = full(store, &ada, "ingest").await;
    let sales = full(store, &ada, "sales").await;
    let id = ingest.space.id;
    // Several connections of the pool keep each statement.
    let read_all = || async {
        let one = || async {
            let space = store.space(id).await.unwrap().unwrap();
            let rules = store.list_access_rules(id).await.unwrap();
            let grants = store.grants_of_user(ada.id).await.unwrap();
            let notify = store.notify(id).await.unwrap().unwrap();
            (space.owner, rules, grants, notify.owner)
        };
        let all = tokio::join!(one(), one(), one(), one(), one(), one());
        assert_eq!(all.0, all.5);
        all.0
    };
    let write = |space: Space| async move {
        let one = |n: i64| {
            let mut to = space.clone();
            to.updated_at = T0 + n;
            async move { store.update_space(&to).await }
        };
        // One of them has the revision; the rest are conflicts, on
        // connections of their own.
        let all = tokio::join!(one(1), one(2), one(3), one(4), one(5), one(6));
        [all.0, all.1, all.2, all.3, all.4, all.5]
    };
    let before = read_all().await;
    assert_eq!(before.0, Owner::User(ada.id));
    let written = write(sales.space.clone()).await;
    let now = written.into_iter().find_map(Result::ok).unwrap();

    let second = store.clone();
    testing_galaxies::add_later_columns(&second).await.unwrap();
    let analytics = GalaxyId::new();
    testing_galaxies::insert_galaxy(&second, analytics, "analytics")
        .await
        .unwrap();
    testing_galaxies::give_to_galaxy(&second, id, analytics)
        .await
        .unwrap();

    // The first read and the first writes after the change run on
    // statements from before it, on connections of their own.
    let read = store.space(id).await.unwrap().unwrap();
    assert_eq!(read.owner, Owner::Galaxy(analytics));
    let written = write(now).await;
    assert_eq!(written.iter().filter(|w| w.is_ok()).count(), 1);
    for refused in written.into_iter().filter_map(Result::err) {
        assert_eq!(refused, StoreError::Conflict);
    }
    let after = read_all().await;
    assert_eq!(after.0, Owner::Galaxy(analytics));
    assert_eq!((after.1, after.2, after.3), (before.1, before.2, before.3));
}

/// No write changes a space whose stored owner this release does not know
/// (DL-4), whatever owner the caller believes in. A galaxy's space is
/// written as a personal one is, but for the acts of an owner as a person.
pub async fn no_write_changes_a_space_of_an_unknown_owner(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let ingest = full(store, &ada, "ingest").await;
    let odd = full(store, &ada, "odd").await;
    let sales = full(store, &ada, "sales").await;
    let analytics = GalaxyId::new();
    testing_galaxies::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    testing_galaxies::give_to_galaxy(store, ingest.space.id, analytics)
        .await
        .unwrap();
    testing_galaxies::bind_rule(store, ingest.space.id, Principal::User(ada.id))
        .await
        .unwrap();
    testing_galaxies::write_owners(store, odd.space.id, None, None)
        .await
        .unwrap();
    let mover = [
        "move_space into a galaxy",
        "move_space by an offer",
        "put_offer",
        "delete_offer",
    ];
    let (of_ada, of_analytics) = (Owner::User(ada.id), Owner::Galaxy(analytics));
    for believed in [of_ada, of_analytics] {
        let before = everything(store, &odd).await;
        let mut let_through = Vec::new();
        for (name, refused) in every_write(store, &odd, believed).await {
            if refused != Some(ELSEWHERE) {
                let_through.push((name, refused));
            }
        }
        let is = store.space(odd.space.id).await.unwrap().unwrap().revision;
        for (name, refused) in [
            (
                mover[0],
                refusal(
                    store
                        .move_space(
                            odd.space.id,
                            is,
                            MoveTo::Galaxy(analytics),
                            T0,
                            &move_events(odd.space.id),
                        )
                        .await,
                ),
            ),
            (
                mover[1],
                refusal(
                    store
                        .move_space(
                            odd.space.id,
                            is,
                            MoveTo::Offered(ada.id),
                            T0,
                            &move_events(odd.space.id),
                        )
                        .await,
                ),
            ),
            (
                mover[2],
                refusal(
                    store
                        .put_offer(&offer_of(&odd.space, ada.id, ada.id, T0))
                        .await,
                ),
            ),
            (
                mover[3],
                refusal(store.delete_offer(odd.space.id, None).await),
            ),
        ] {
            if refused != Some(ELSEWHERE) {
                let_through.push((name, refused));
            }
        }
        assert_eq!(let_through, [], "written for {believed:?}");
        assert_eq!(everything(store, &odd).await, before);
    }
    let mut written = every_write(store, &sales, of_ada).await;
    let of_a_galaxy = every_write(store, &ingest, of_analytics).await;
    let mut differ = Vec::new();
    for ((name, personal), (_, galaxys)) in written.iter().zip(&of_a_galaxy) {
        assert_ne!(personal, &Some(ELSEWHERE), "{name} on a personal space");
        if personal != galaxys {
            differ.push((*name, personal.clone(), galaxys.clone()));
        }
    }
    let refused = |name| (name, None, Some(StoreError::Conflict));
    assert_eq!(differ, [refused("set_approved"), refused("put_attachment")]);
    written.extend([
        ("move_space", None),
        ("put_offer", None),
        ("delete_offer", None),
    ]);
    let called: Vec<&str> = written.iter().map(|(name, _)| *name).collect();
    every_write_method_is_decided_on(&called);
}

/// The deletion of an account, a group or an integration is about the whole
/// Hub and stays allowed: it takes what names the one deleted from every
/// space, a galaxy's too. The space loses the source that a deleted account
/// set; what the account made for others stays.
pub async fn hub_wide_deletes_reach_a_galaxys_space(store: &HubStore) {
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    let ingest = full(store, &ada, "ingest").await;
    let id = ingest.space.id;
    for principal in [Principal::User(bob.id), Principal::Group(team.id)] {
        let given = rule(&ingest.space, principal, SpaceRole::Viewer);
        store.put_access_rule(&given).await.unwrap();
    }
    let mut source = super::hooks::source_of(id, &ingest.integration, &bob);
    source.follow = false;
    store.put_source(&source).await.unwrap();
    let runs = super::hooks::run_hook(id, &bob, "nightly", "hash-of-bob");
    store.insert_hook(&runs, 10).await.unwrap();
    let analytics = GalaxyId::new();
    testing_galaxies::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    testing_galaxies::give_to_galaxy(store, id, analytics)
        .await
        .unwrap();
    assert!(store.source(id).await.unwrap().is_some());

    store.delete_user(bob.id, bob.revision).await.unwrap();
    assert_eq!(store.source(id).await.unwrap(), None);
    let hooks = store.hooks_of_space(id).await.unwrap();
    assert_eq!(
        hooks.iter().map(|h| h.id).collect::<Vec<_>>(),
        [ingest.hook.id]
    );
    assert_eq!(store.attachments(id).await.unwrap().len(), 1);

    store.delete_group(team.id, team.revision).await.unwrap();
    let left = store.list_access_rules(id).await.unwrap();
    let left: Vec<Principal> = left.iter().map(|r| r.principal).collect();
    assert_eq!(left, [Principal::User(ada.id)]);

    store
        .delete_integration(ingest.integration.id)
        .await
        .unwrap();
    assert_eq!(store.attachments(id).await.unwrap(), []);
    let read = store.space(id).await.unwrap().unwrap();
    assert_eq!(read.owner, Owner::Galaxy(analytics));
}

/// The writes that `every_write` does not call, each group with why. A new
/// write method belongs in one of the two.
const NOT_REFUSED: &[(&str, &[&str])] = &[
    (
        "leaves such a space as it is and answers no error: tested by \
         `the_clean_up_leaves_a_space_of_an_unknown_owner`",
        &[
            "purge_gone_variants",
            "prune_runs",
            "delete_version",
            "delete_output",
        ],
    ),
    (
        "leaves such a space as it is and answers no error: tested by \
         `the_upgrade_gives_a_galaxys_space_no_backend`",
        &[
            "assign_unassigned",
            "assign_before_first_start",
            "record_backends_at_start",
        ],
    ),
    (
        "makes a space, and knows its owner",
        &["insert_space", "insert_space_in_galaxy"],
    ),
    (
        "the store does not ask who owns the space; the deployer does, and does not call it \
         for such a space: tested by openseat-deploy's `tests/galaxies.rs`, \
         `tests/follow.rs` and `tests/foreign.rs`",
        &[
            "insert_run",
            "request_run",
            "take_run",
            "fire_run",
            "fire_schedule",
            "delete_bundle",
            "delete_foreign_bundle",
            "set_schedule_next",
            "reset_schedule_mark",
            "try_followed_commit",
        ],
    ),
    (
        "of a space or shared by several: the deployer does not call it for the private \
         environment of such a space, tested by openseat-deploy's `tests/galaxies.rs`",
        &["delete_environment"],
    ),
    (
        "the store does not ask who owns the space; the Hub's `Placement` does, right before \
         it calls this: tested by openseat-hub's `tests/placement_port.rs`",
        &["claim_place"],
    ),
    (
        "a time that every node works out again from the schedule and its mark, which stays",
        &["forget_schedule_nexts"],
    ),
    (
        "work under way, which comes to its end whoever owns the space (A4)",
        &[
            "update_run",
            "update_run_as",
            "end_run",
            "end_run_as",
            "set_run_deadline",
            "move_run",
            "move_queued_runs",
            "set_deployment_run",
            "insert_output",
            "insert_output_as",
            "put_stray_unit",
            "delete_stray_unit",
            "update_deployment",
            "end_deployment",
            "end_deployment_proving",
            "update_deployment_proving",
            "set_deployment_source",
            "update_change",
            "insert_end_event",
            "insert_remote_instance",
            "insert_counted_remote_instance",
            "change_remote_instance",
            "take_remote_instance",
            "delete_ended_remote_instances",
            "allocate_container_uid",
            "release_place",
            "shrink_place",
            "restamp_place",
            "declare_place",
            "make_place",
            "raise_wanted",
            "set_own_entries",
            "hold_space",
            "free_space",
            "free_ended_holder",
            "take_back_spaces",
            "free_drained_holder",
            "confirm_several_nodes",
            "update_rebuild_space",
            "update_rebuild_space_remains",
            "insert_remain",
            "note_remain_try",
            "delete_remain",
        ],
    ),
    (
        "asked for by a person, and the API refuses it; the follower calls it too, and the \
         deployer asks first who owns the space",
        &["stop_following"],
    ),
    (
        "asked for by a person for many spaces: the deployer marks such a space as skipped, and \
         the rebuild of the others goes on",
        &["insert_rebuild"],
    ),
    (
        "of a galaxy's volume, which is no space's; what mounts it in a space asks who owns the \
         space",
        &[
            "insert_volume",
            "allocate_volume_group",
            "step_volume",
            "resize_volume",
            "set_shared_writers",
            "delete_volume",
            "restore_volume",
            "forget_former_user",
        ],
    ),
    (
        "only removes access",
        &[
            "delete_grant",
            "delete_user",
            "delete_user_keeping_an_admin",
            "delete_group",
            "delete_integration",
            "delete_content_sessions_of_space",
        ],
    ),
    (
        "needed: it is about the whole Hub, and keeps the rows of every space whole",
        &[
            "delete_role",
            "update_integration",
            "reseal_secret",
            "reseal_generated_value",
            "reseal_integration_secret",
            "reseal_connection",
            "reseal_hook",
            "reseal_notify",
        ],
    ),
    (
        "a counter or a mark, or a message to be sent",
        &[
            "touch_grant",
            "undo_followed_try",
            "note_tried_commit",
            "give_up_tried_commit",
            "claim_early_poll",
            "record_hook_outcome",
            "tell_hook_expiring",
            "enqueue_deployment_notify",
            "enqueue_notify",
            "tell_notify",
            "notify_delivered",
            "notify_retry",
            "notify_give_up",
            "give_up_old_notify_rows",
            "enqueue_follow_mail",
            "mark_mail_done",
            "delete_mail",
            "postpone_mail",
            "add_mail_count",
            "delete_mail_counts_before",
            "set_mail_off",
        ],
    ),
    (
        "accounts, groups, galaxies, roles and sign-ins: nothing that belongs to a space",
        &[
            "insert_user",
            "update_user",
            "update_user_keeping_an_admin",
            "insert_group",
            "update_group",
            "insert_role",
            "update_role",
            "set_group_server_role",
            "write_group",
            "insert_galaxy",
            "update_galaxy",
            "delete_galaxy",
            "put_galaxy_member",
            "delete_galaxy_member",
            "add_group_member",
            "remove_group_member",
            "set_group_members",
            "set_groups_of_user_from",
            "insert_identity",
            "delete_identity",
            "insert_token",
            "touch_token",
            "delete_token",
            "delete_credentials_of_user",
            "delete_expired_tokens",
            "put_login_attempt",
            "reserve_login_attempt",
            "reserve_login_attempts",
            "delete_login_attempt",
            "delete_passed_login_attempts",
            "insert_session",
            "touch_session",
            "prove_session",
            "delete_session",
            "delete_sessions_of_user",
            "delete_expired_sessions",
            "insert_content_session",
            "delete_expired_content_sessions",
            "insert_auth_code",
            "use_auth_code",
            "delete_expired_auth_codes",
            "insert_dashboard_code",
            "use_dashboard_code",
            "issue_dashboard_token",
            "end_dashboard_tokens",
            "delete_expired_dashboard",
            "insert_review",
            "use_review",
            "finish_review",
            "prove_review",
            "empty_expired_reviews",
            "empty_running_reviews",
            "delete_expired_reviews",
            "record_provider",
            "insert_device_code",
            "start_device_code",
            "decide_device_code",
            "poll_device_code",
            "delete_approved_device_codes_of_user",
            "delete_expired_device_codes",
            "insert_saml_request",
            "count_saml_refusal",
            "claim_saml_request",
            "finish_saml_sign_in",
            "delete_expired_saml_rows",
            "insert_integration",
            "put_connection",
            "replace_connection_tokens",
            "set_connection_state",
            "delete_connection",
            "record_sign_in",
        ],
    ),
    (
        "the Hub, its members, its backends and what spaces share: nothing that belongs to a space",
        &[
            "acquire_lease",
            "release_lease",
            "mark_left",
            "hold_lease",
            "drop_lease",
            "renew_lease",
            "drop_lease_of",
            "join_member",
            "activate_member",
            "witness_member",
            "record_member_fingerprints",
            "beat",
            "drain_member",
            "declare_gone",
            "clean_member",
            "leave_member",
            "delete_ended_members",
            "set_member_pod",
            "set_remote_sweep",
            "insert_events",
            "delete_events_before",
            "insert_environment",
            "set_environment_state",
            "touch_environment",
            "claim_environment",
            "finish_environment_claim",
            "release_environment_claim",
            "forget_old_tree",
            "claim_cache",
            "release_cache",
            "record_image",
            "forget_images",
            "sync_backends",
            "set_backend_state",
            "record_protections",
            "finish_rebuild",
            "end_rebuild",
        ],
    ),
];

/// Every write method of the store is called by `every_write` or named,
/// with its reason, in [`NOT_REFUSED`]: one added later is decided on.
fn every_write_method_is_decided_on(called: &[&'static str]) {
    let mut decided: Vec<&str> = called.to_vec();
    for (reason, methods) in NOT_REFUSED {
        assert!(!reason.is_empty());
        decided.extend(*methods);
    }
    decided.sort_unstable();
    let mut methods: Vec<&str> = crate::postgres::kinds::KINDS
        .iter()
        .map(|(name, _, _)| *name)
        .collect();
    methods.sort_unstable();
    let undecided: Vec<_> = methods.iter().filter(|m| !decided.contains(m)).collect();
    assert_eq!(
        undecided,
        Vec::<&&str>::new(),
        "write methods not decided on"
    );
    assert_eq!(decided, methods, "a method named twice, or that is none");
}

/// Hands `space` to the galaxy `analytics`.
async fn given_away(store: &HubStore, space: &Space) -> GalaxyId {
    let analytics = GalaxyId::new();
    testing_galaxies::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    testing_galaxies::give_to_galaxy(store, space.id, analytics)
        .await
        .unwrap();
    analytics
}

/// The hourly clean-up takes nothing of a space whose owner is not known, and
/// meets no error that it would report each time; it goes on with the others,
/// those of a galaxy too.
pub async fn the_clean_up_leaves_a_space_of_an_unknown_owner(store: &HubStore) {
    use crate::model::VARIANT_KEPT_MS;
    use openseat_types::api::runs::RunState;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    // All but `odd` have a variant that is recorded as gone; `odd` has one
    // that a Hub before the seven days left, with no record.
    let mut spaces = Vec::new();
    for name in ["ingest", "sales", "board", "odd"] {
        let of = full(store, &ada, name).await;
        // A version without a run, and a run without an output.
        let files = bundle(&of.space, &format!("sha256:2-{name}"));
        store.insert_bundle(&files).await.unwrap();
        let spare = store.insert_version(&version(&files)).await.unwrap();
        let mut bare = super::runs::run(&of.version, &ada);
        store.insert_run(&bare).await.unwrap();
        bare.state = RunState::Succeeded;
        bare.finished_at = Some(T0 + 5);
        let bare = store.update_run(&bare, RunState::Queued).await.unwrap();
        spaces.push((of, spare, bare));
    }
    let rendered = |of: &Full| {
        let mut run = super::runs::run(&of.version, &ada);
        run.variant = "apac".to_owned();
        run
    };
    let mail_of = |of: &Full| {
        let mut mail = super::mail::settings(of.space.id, ada.id, &["owner"], &[]);
        mail.variant = "apac".to_owned();
        mail
    };
    let mut of_variants = Vec::new();
    for (of, _, _) in &spaces {
        let run = rendered(of);
        store.insert_run(&run).await.unwrap();
        let output = super::runs::output(&run);
        let mail = mail_of(of);
        of_variants.push((output, mail));
    }
    for (n, (output, mail)) in of_variants.iter().enumerate() {
        if n < 3 {
            store.insert_output(output).await.unwrap();
            store.put_mail_settings(mail, 0).await.unwrap();
        }
    }
    let gone_at = T0 + 10;
    assert_eq!(store.purge_gone_variants(gone_at).await.unwrap(), []);
    store.insert_output(&of_variants[3].0).await.unwrap();
    store.put_mail_settings(&of_variants[3].1, 0).await.unwrap();

    let [ingest, sales, board, odd] = &spaces[..] else {
        panic!("four spaces")
    };
    // `ingest` has both owners, `odd` has none, and `board` is a galaxy's.
    let analytics = given_away(store, &board.0.space).await;
    testing_galaxies::write_owners(store, ingest.0.space.id, Some(ada.id), Some(analytics))
        .await
        .unwrap();
    testing_galaxies::write_owners(store, odd.0.space.id, None, None)
        .await
        .unwrap();
    for (of, _, _) in [ingest, odd] {
        assert_eq!(
            store.space(of.space.id).await.unwrap().unwrap().owner,
            Owner::Unknown
        );
    }
    let kept = || async {
        let mut all = Vec::new();
        for (of, _, _) in [ingest, odd] {
            all.push((
                everything(store, of).await,
                store.gone_variants(of.space.id).await.unwrap(),
                store.list_runs(of.space.id, None, 50).await.unwrap(),
            ));
        }
        all
    };
    let before = kept().await;
    assert_eq!((before[0].1.len(), before[1].1.len()), (1, 0));

    let purged = store
        .purge_gone_variants(gone_at + VARIANT_KEPT_MS)
        .await
        .unwrap();
    assert_eq!(purged.len(), 2);
    for (n, of) in [(1, &sales.0), (2, &board.0)] {
        let one = purged.iter().find(|p| p.space_id == of.space.id).unwrap();
        assert_eq!(one.outputs, [of_variants[n].0.id]);
    }
    for (of, spare, _) in [ingest, odd] {
        // As one in use, which the clean-up goes past: `Ok` would have it
        // remove the files.
        assert_eq!(
            store.delete_version(spare.id, T0 + 20).await,
            Err(StoreError::InUse)
        );
        assert_eq!(
            store.delete_output(of.output.id).await,
            Err(StoreError::InUse)
        );
        assert_eq!(store.prune_runs(of.space.id, 0, T0 + 20).await.unwrap(), []);
    }
    assert_eq!(kept().await, before);

    for (of, spare, bare) in [sales, board] {
        store.delete_version(spare.id, T0 + 20).await.unwrap();
        assert_eq!(store.version(spare.id).await.unwrap(), None);
        store.delete_output(of.output.id).await.unwrap();
        assert_eq!(store.output(of.output.id).await.unwrap(), None);
        let pruned = store.prune_runs(of.space.id, 0, T0 + 20).await.unwrap();
        assert!(pruned.contains(&bare.id));
    }
}

/// What gives the rows of before the upgrade a backend neither counts nor
/// writes a space that no account owns, its versions and its environments.
pub async fn the_upgrade_gives_a_galaxys_space_no_backend(store: &HubStore) {
    use crate::model::{AtStart, BackendsAtStart};
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    // A space with a deployment, a version, an environment of its own and
    // a shared one that only this version uses; none has a backend.
    let waiting = |name: &'static str| {
        let ada = &ada;
        async move {
            let made = space(name, ada);
            store.insert_space(&made).await.unwrap();
            let files = bundle(&made, &format!("sha256:{name}"));
            store.insert_bundle(&files).await.unwrap();
            store.lock_space(&deployment(&files, ada)).await.unwrap();
            let mut own = super::environment(&format!("own-{name}"));
            own.private_space_id = Some(made.id);
            store.insert_environment(&own).await.unwrap();
            let shared = super::environment(&format!("shared-{name}"));
            store.insert_environment(&shared).await.unwrap();
            let mut first = version(&files);
            first.environment_id = Some(shared.id);
            let first = store.insert_version(&first).await.unwrap();
            (made, first)
        }
    };
    let backends = |name: &'static str, of: &(Space, Version)| {
        let (space, version) = (of.0.id, of.1.id);
        async move {
            [
                store.space_backend(space).await.unwrap(),
                store.version_backend(version).await.unwrap(),
                store
                    .environment_backend(&format!("own-{name}"))
                    .await
                    .unwrap(),
                store
                    .environment_backend(&format!("shared-{name}"))
                    .await
                    .unwrap(),
            ]
        }
    };
    let nothing = [None, None, None, None];
    let ingest = waiting("ingest").await;
    let odd = waiting("odd").await;
    assert_eq!(store.unassigned().await.unwrap(), 2);
    let analytics = given_away(store, &ingest.0).await;
    // Both owners at once: `owner_id` alone does not tell.
    testing_galaxies::write_owners(store, odd.0.id, Some(ada.id), Some(analytics))
        .await
        .unwrap();
    assert_eq!(store.unassigned().await.unwrap(), 0);

    let assigned = store
        .assign_before_first_start("default", None, T0 + 1)
        .await
        .unwrap();
    assert_eq!(assigned, Some(0));
    assert_eq!(backends("ingest", &ingest).await, nothing);
    assert_eq!(backends("odd", &odd).await, nothing);
    // The start is not refused for them, and gives them nothing.
    let configured = super::backends::configured(&[("default", "systemd")]);
    let start = |default_takes_spaces| BackendsAtStart {
        configured: &configured,
        default: "default",
        default_takes_spaces,
        now: T0 + 2,
    };
    let recorded = store.record_backends_at_start(start(false)).await.unwrap();
    assert_eq!(
        recorded,
        AtStart::Recorded {
            assigned: None,
            environments: 0
        }
    );
    assert_eq!(backends("ingest", &ingest).await, nothing);
    assert_eq!(backends("odd", &odd).await, nothing);

    // A personal space beside them is given one, with what it uses.
    let sales = waiting("sales").await;
    assert_eq!(store.unassigned().await.unwrap(), 1);
    assert_eq!(store.assign_unassigned("default", T0 + 3).await.unwrap(), 1);
    let given = Some("default".to_owned());
    assert_eq!(
        backends("sales", &sales).await,
        [given.clone(), given.clone(), given.clone(), given]
    );
    assert_eq!(backends("ingest", &ingest).await, nothing);
    assert_eq!(backends("odd", &odd).await, nothing);
}

/// A space role that a galaxy's role gives on its spaces is named, so it is
/// in use. A role belongs to the whole Hub: one that is replaced is replaced
/// in the rules of a galaxy's space too, and a bound rule stays bound.
pub async fn a_role_a_galaxy_names_is_in_use_and_a_replaced_one_keeps_the_bond(store: &HubStore) {
    use super::roles::{K2, custom};
    use openseat_types::permissions::{Perm, RoleKind};
    const GALAXY_ROLE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a71";
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let ingest = space("ingest", &ada);
    store.insert_space(&ingest).await.unwrap();
    store
        .insert_role(&custom(
            RoleKind::Space,
            K2,
            "log-reader",
            &[Perm::SpaceOpen],
        ))
        .await
        .unwrap();
    let held = rule(
        &ingest,
        Principal::User(ada.id),
        SpaceRole::Custom(K2.parse().unwrap()),
    );
    store.put_access_rule(&held).await.unwrap();
    given_away(store, &ingest).await;
    testing_galaxies::bind_rule(store, ingest.id, held.principal)
        .await
        .unwrap();
    testing_roles::insert_raw_role(store, "galaxy", GALAXY_ROLE, "steward", "galaxy.open")
        .await
        .unwrap();
    testing_galaxies::write_space_role(store, "galaxy", GALAXY_ROLE, K2)
        .await
        .unwrap();
    for replacement in [None, Some("viewer")] {
        assert_eq!(
            store
                .delete_role(RoleKind::Space, K2, 1, replacement, T0)
                .await,
            Err(StoreError::InUse)
        );
    }
    assert!(store.role(RoleKind::Space, K2).await.unwrap().is_some());

    testing_galaxies::write_space_role(store, "galaxy", GALAXY_ROLE, "viewer")
        .await
        .unwrap();
    store
        .delete_role(RoleKind::Space, K2, 1, Some("viewer"), T0)
        .await
        .unwrap();
    assert_eq!(
        store.list_access_rules(ingest.id).await.unwrap(),
        [AccessRule {
            role: SpaceRole::Viewer,
            galaxy_bound: true,
            ..held
        }]
    );
}

/// The notification of a space whose recorded owner is of an unknown kind is
/// not written over: what that kind means for it is not known.
pub async fn a_notification_recorded_for_an_unknown_owner_is_not_written(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = full(store, &ada, "sales").await;
    let id = sales.space.id;
    let mut wanted = super::notify::notify_of(&sales.space, &ada);
    testing_galaxies::write_owner_kind(store, OwnerKindAt::Notify(id), UNKNOWN_KIND)
        .await
        .unwrap();
    let before = store.notify(id).await.unwrap().unwrap();
    wanted.revision = before.revision;
    assert_eq!(
        store
            .put_notify(&wanted, before.revision, NotifyWait::Keep)
            .await,
        Err(ELSEWHERE)
    );
    assert_eq!(store.notify(id).await.unwrap(), Some(before));
    // A galaxy that had the space is a former owner, as an account is: the
    // whole owner is written over.
    testing_galaxies::write_owner_kind(store, OwnerKindAt::Notify(id), "galaxy")
        .await
        .unwrap();
    let put = store
        .put_notify(&wanted, wanted.revision, NotifyWait::Keep)
        .await
        .unwrap();
    assert_eq!(put.owner, Owner::User(ada.id));
    assert_eq!(store.notify(id).await.unwrap(), Some(put));
}

/// A bound rule in a list of rules, and a control revision for a grant of an
/// account's space, are refused, not dropped: a rule that lost its bond would
/// give more than was meant (review of A1).
pub async fn a_bond_or_a_control_revision_out_of_place_is_refused<S: Store>(store: &S) {
    let refused = StoreError::Invalid(BOUND_NOT_WRITTEN);
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let kept = rule(&sales, Principal::User(ada.id), SpaceRole::Viewer);
    store.put_access_rule(&kept).await.unwrap();
    let bound = AccessRule {
        galaxy_bound: true,
        ..rule(
            &sales,
            Principal::User(UserId::new()),
            SpaceRole::Collaborator,
        )
    };
    let both = [kept.clone(), bound.clone()];
    assert_eq!(store.put_access_rule(&bound).await, Err(refused.clone()));
    assert_eq!(
        store.replace_access_rules(sales.id, &both).await,
        Err(refused.clone())
    );
    assert_eq!(
        store.write_access(&sales, &both, &[]).await,
        Err(refused.clone())
    );
    assert_eq!(store.list_access_rules(sales.id).await.unwrap(), [kept]);
    assert_eq!(store.space(sales.id).await.unwrap(), Some(sales.clone()));

    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    store
        .put_connection(&connection(&ada, &github))
        .await
        .unwrap();
    store
        .put_attachment(
            &attachment_of(&sales, &github, AttachedAs::Viewer, &ada),
            sales.owner,
        )
        .await
        .unwrap();
    let plain = grant_of(&ada, &sales, &github);
    let numbered = Grant {
        control_revision: Some(1),
        ..plain.clone()
    };
    let answer = store.put_grant(&numbered).await;
    assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
    assert_eq!(store.grants_of_user(ada.id).await.unwrap(), []);
    store.put_grant(&plain).await.unwrap();
}

/// Migration 40 on a database of the release before: no row of `spaces`
/// changes but for the empty `galaxy_id`, no row of any other table is lost
/// or changed, every rule is unbound, every recorded owner is an account,
/// and there is no galaxy.
pub async fn the_upgrade_changes_no_space(store: HubStore, reopen: impl AsyncFnOnce() -> HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    // One with a version that is active, a run's output that is served, and
    // a row in every table a space has.
    let ingest = full(&store, &ada, "ingest").await;
    let mut active = ingest.space.clone();
    active.active_version_id = Some(ingest.version.id);
    store.activate_job_version(&active, None).await.unwrap();
    assert!(
        store
            .publish_output(ingest.output.id, T0 + 4)
            .await
            .unwrap()
    );
    // One made by another program.
    let mut report = space("report", &ada);
    report.external = Some(External {
        name: "My report".to_owned(),
        id: 0,
    });
    store.insert_space(&report).await.unwrap();
    let files = bundle(&report, "sha256:report");
    store.insert_bundle(&files).await.unwrap();
    store.lock_space(&deployment(&files, &ada)).await.unwrap();
    // One with a backend.
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    store
        .record_space_backend(sales.id, "process")
        .await
        .unwrap();

    testing_galaxies::undo(&store).await.unwrap();
    let old = testing_galaxies::schema(&store).await.unwrap();
    assert!(!old.tables.contains_key("galaxies"));
    let before = testing_galaxies::rows(&store, &old).await.unwrap();
    store.close().await;
    drop(store);
    let set = |table: &str, column: &str| {
        let values = &before[&(table.to_owned(), column.to_owned())];
        values.iter().flatten().count()
    };
    assert_eq!(set("spaces", "id"), 3);
    for column in [
        "active_version_id",
        "current_output_id",
        "external_name",
        "external_id",
        "backend",
    ] {
        assert!(set("spaces", column) > 0, "no space has a `{column}`");
    }
    for table in [
        "access_rules",
        "addresses",
        "deployments",
        "outputs",
        "versions",
    ] {
        assert!(set(table, "space_id") > 0, "`{table}` is empty");
    }
    assert!(set("grants", "owner_id") > 0 && set("space_notify", "owner_id") > 0);

    let store = reopen().await;
    let after = testing_galaxies::rows(&store, &old).await.unwrap();
    // The rows these tables gain are the migration's own.
    let own = ["access_revision", "roles", "schema_migrations"];
    for ((table, column), values) in &before {
        if !own.contains(&table.as_str()) {
            let now = &after[&(table.clone(), column.clone())];
            assert_eq!(now, values, "the column `{column}` of `{table}` changed");
        }
    }
    assert_eq!(
        testing_galaxies::broken_references(&store).await.unwrap(),
        0
    );
    let new = testing_galaxies::schema(&store).await.unwrap();
    let now = testing_galaxies::rows(&store, &new).await.unwrap();
    let all = |table: &str, column: &str, wanted: &[&str]| {
        let values = &now[&(table.to_owned(), column.to_owned())];
        assert!(!values.is_empty(), "`{table}` is empty");
        for value in values {
            let value = value.as_deref().unwrap_or("null").trim_matches('\'');
            assert!(wanted.contains(&value), "`{table}`.`{column}` is {value}");
        }
    };
    all("spaces", "galaxy_id", &["null"]);
    all("access_rules", "galaxy_bound", &["0", "false"]);
    all("grants", "owner_kind", &["user"]);
    all("grants", "control_revision", &["null"]);
    all("space_notify", "owner_kind", &["user"]);
    let made: Vec<&String> = new
        .tables
        .keys()
        .filter(|name| !old.tables.contains_key(*name))
        .collect();
    assert_eq!(
        made,
        [
            "cargo_cache_generations",
            "galaxies",
            "galaxy_members",
            "galaxy_volumes",
            "space_generated_values",
            "space_offers",
            "volume_former_users",
            "volume_mounts"
        ]
    );
    for ((table, column), values) in &now {
        if made.contains(&table) {
            assert!(values.is_empty(), "`{table}`.`{column}` has rows");
        }
    }
    let indexes: Vec<(&str, Vec<&str>, bool, bool)> = new.tables["spaces"]
        .indexes
        .iter()
        .map(|(name, index)| {
            (
                name.as_str(),
                index.columns.iter().map(String::as_str).collect(),
                index.unique,
                index.predicate.is_some(),
            )
        })
        .collect();
    assert_eq!(
        indexes,
        [
            ("spaces_backend", vec!["backend"], false, false),
            ("spaces_external_id", vec!["external_id"], true, false),
            (
                "spaces_galaxy_external_name",
                vec!["galaxy_id", "external_name"],
                true,
                true
            ),
            ("spaces_galaxy_id", vec!["galaxy_id"], false, false),
            (
                "spaces_owner_external_name",
                vec!["owner_id", "external_name"],
                true,
                true
            ),
            ("spaces_owner_id", vec!["owner_id"], false, false),
        ]
    );
    // And the store reads them.
    for made in [&ingest.space, &report, &sales] {
        let read = store.space(made.id).await.unwrap().unwrap();
        assert_eq!(read.owner, Owner::User(ada.id), "{}", made.name);
    }
}

/// A space has an account or a galaxy for its owner: the database refuses
/// both and neither, and the store writes no other owner than an account.
pub async fn a_space_has_exactly_one_owner(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let analytics = GalaxyId::new();
    testing_galaxies::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    let (person, galaxy) = ((Some(ada.id), None), (None, Some(analytics)));
    let wrong = [(Some(ada.id), Some(analytics)), (None, None)];
    for owners in wrong {
        assert_eq!(
            testing_galaxies::insert_raw_space(store, "odd", owners, None).await,
            Err(ErrorKind::CheckViolation),
            "inserted with {owners:?}"
        );
    }
    let mine = testing_galaxies::insert_raw_space(store, "mine", person, None)
        .await
        .unwrap();
    let theirs = testing_galaxies::insert_raw_space(store, "theirs", galaxy, None)
        .await
        .unwrap();
    for id in [mine, theirs] {
        for owners in wrong {
            assert_eq!(
                testing_galaxies::update_raw_owners(store, id, owners).await,
                Err(ErrorKind::CheckViolation),
                "updated to {owners:?}"
            );
        }
    }
    // One owner may become the other.
    testing_galaxies::update_raw_owners(store, mine, galaxy)
        .await
        .unwrap();
    testing_galaxies::update_raw_owners(store, theirs, person)
        .await
        .unwrap();
    // A galaxy that is not there owns nothing.
    assert_eq!(
        testing_galaxies::update_raw_owners(store, mine, (None, Some(GalaxyId::new()))).await,
        Err(ErrorKind::ForeignKeyViolation)
    );
    // The store's own check, for an owner that is no account.
    for owner in [Owner::Galaxy(analytics), Owner::Unknown] {
        let mut made = space("made", &ada);
        made.owner = owner;
        assert!(
            matches!(store.insert_space(&made).await, Err(StoreError::Invalid(_))),
            "{owner:?}"
        );
        let mut read = store.space(theirs).await.unwrap().unwrap();
        read.owner = owner;
        assert!(
            matches!(store.update_space(&read).await, Err(StoreError::Invalid(_))),
            "{owner:?}"
        );
    }
    assert_eq!(store.space_by_name("made").await.unwrap(), None);
}

/// The four galaxy roles that the migration seeds are those of the
/// catalogue (GX-10).
pub async fn the_seeded_galaxy_roles_are_the_catalogues(store: &HubStore) {
    use crate::model::RolePerms;
    use openseat_types::permissions::{RoleKind, SEEDED};
    let mut listed = store.list_roles().await.unwrap();
    listed.retain(|row| row.kind == RoleKind::Galaxy);
    let names: Vec<&str> = listed.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, ["admin", "member", "owner", "publisher"]);
    for row in &listed {
        let key = row.key.as_str();
        let of = openseat_types::permissions::seeded(RoleKind::Galaxy, key).unwrap();
        assert_eq!(row.name, of.key);
        assert_eq!(row.permissions.set(RoleKind::Galaxy), of.perms, "{key}");
        assert_eq!(row.permissions == RolePerms::All, of.locked, "{key}");
        assert_eq!(row.space_role.as_deref(), of.space_role, "{key}");
        assert_eq!((row.locked, row.seeded), (of.locked, true), "{key}");
        assert_eq!((&row.reach, &row.every_space), (&None, &None), "{key}");
        assert_eq!(row.revision, 1, "{key}");
        assert!(row.created_at > 0 && row.created_at == row.updated_at);
        assert!(!row.description.is_empty(), "{key}");
        let stored = testing_roles::raw_permissions(store, "galaxy", key)
            .await
            .unwrap();
        assert_eq!(stored, row.permissions.to_stored(), "{key}");
        let read = store.role(RoleKind::Galaxy, key).await.unwrap();
        assert_eq!(read.as_ref(), Some(row));
    }
    let of_catalogue = SEEDED.iter().filter(|r| r.kind == RoleKind::Galaxy).count();
    assert_eq!(listed.len(), of_catalogue);
    // Only a galaxy role gives a space role.
    for row in store.list_roles().await.unwrap() {
        assert_eq!(row.space_role.is_some(), row.kind == RoleKind::Galaxy);
    }
    // The roles changed once more after migration 39 made them.
    assert_eq!(store.access_revision().await.unwrap(), 2);
}

/// The name that a program knows a space by is one owner's: it is free in
/// another galaxy and for an account, and taken in the same galaxy. The
/// empty name is no name.
pub async fn a_name_of_a_connect_item_is_free_in_another_galaxy(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (one, two) = (GalaxyId::new(), GalaxyId::new());
    for (id, name) in [(one, "analytics"), (two, "finance")] {
        testing_galaxies::insert_galaxy(store, id, name)
            .await
            .unwrap();
    }
    let in_one = (None, Some(one));
    let in_two = (None, Some(two));
    let of_ada = (Some(ada.id), None);
    let mut number = 100;
    let mut insert = async |owners, external: &str| {
        number += 1;
        let name = format!("item-{number}");
        testing_galaxies::insert_raw_space(store, &name, owners, Some((external, number)))
            .await
            .map(|_| ())
    };
    for owners in [in_one, in_two, of_ada] {
        assert_eq!(insert(owners, "Report").await, Ok(()));
        assert_eq!(
            insert(owners, "Report").await,
            Err(ErrorKind::UniqueViolation),
            "twice for {owners:?}"
        );
        for _ in 0..2 {
            assert_eq!(insert(owners, "").await, Ok(()), "{owners:?}");
        }
    }
}

/// An account of this name, stored.
async fn account(store: &HubStore, name: &str) -> Principal {
    let made = user(name);
    store.insert_user(&made).await.unwrap();
    Principal::User(made.id)
}

/// The galaxy of this name, stored with `owner` as its first owner.
async fn galaxy_of(store: &HubStore, name: &str, owner: Principal) -> Galaxy {
    let made = galaxy(name);
    let first = galaxy_member(&made, owner, "owner");
    store.insert_galaxy(&made, &first, 9).await.unwrap();
    made
}

/// Gives the principal the role in the galaxy.
async fn give(
    store: &HubStore,
    of: &Galaxy,
    principal: Principal,
    role: &str,
) -> StoreResult<GalaxyMember> {
    let revision = store.role(RoleKind::Galaxy, role).await.unwrap();
    let revision = revision.map_or(1, |row| row.revision);
    let member = galaxy_member(of, principal, role);
    let read = member_revision(store, of.id, principal).await;
    store.put_galaxy_member(&member, read, revision).await
}

/// Removes the member as it is now.
async fn take(store: &HubStore, of: &Galaxy, principal: Principal) -> StoreResult<bool> {
    let read = member_revision(store, of.id, principal).await;
    store.delete_galaxy_member(of.id, principal, read, T0).await
}

/// Who is in the galaxy, with which role.
async fn who(store: &HubStore, of: &Galaxy) -> Vec<(Principal, String)> {
    let members = store.galaxy_members(of.id).await.unwrap();
    let mut who: Vec<_> = members.into_iter().map(|m| (m.principal, m.role)).collect();
    who.sort_by_key(|(principal, _)| match principal {
        Principal::User(id) => (0, id.to_string()),
        Principal::Group(id) => (1, id.to_string()),
    });
    who
}

async fn control(store: &HubStore, of: &Galaxy) -> i64 {
    store.galaxy(of.id).await.unwrap().unwrap().control_revision
}

fn user_id(principal: Principal) -> UserId {
    match principal {
        Principal::User(id) => id,
        Principal::Group(_) => panic!("a group"),
    }
}

/// A galaxy and its first owner are both stored, or neither is.
pub async fn a_galaxy_is_made_with_its_first_owner(store: &HubStore) {
    let gown = account(store, "gown").await;
    let mut analytics = galaxy("analytics");
    analytics.title = "Analytics".to_owned();
    analytics.bounds.max_spaces = 7;
    analytics.bounds.later = [("max_calls".to_owned(), 3.into())].into();
    let owner = galaxy_member(&analytics, gown, "owner");
    store.insert_galaxy(&analytics, &owner, 2).await.unwrap();
    assert_eq!(
        store.galaxy(analytics.id).await.unwrap().as_ref(),
        Some(&analytics)
    );
    assert_eq!(
        store.galaxy_by_name("analytics").await.unwrap().as_ref(),
        Some(&analytics)
    );
    assert_eq!(
        store.galaxy_members(analytics.id).await.unwrap(),
        std::slice::from_ref(&owner)
    );
    // The insert is safe to repeat, also at the limit.
    store.insert_galaxy(&analytics, &owner, 1).await.unwrap();
    let mut other = analytics.clone();
    other.title = "Another".to_owned();
    assert_eq!(
        store.insert_galaxy(&other, &owner, 9).await,
        Err(StoreError::Conflict)
    );

    // The name of another, the limit, and an owner that is no account.
    let twin = galaxy("analytics");
    let first = galaxy_member(&twin, gown, "owner");
    assert_eq!(
        store.insert_galaxy(&twin, &first, 9).await,
        Err(StoreError::NameTaken)
    );
    let finance = galaxy("finance");
    let first = galaxy_member(&finance, gown, "owner");
    assert_eq!(
        store.insert_galaxy(&finance, &first, 1).await,
        Err(StoreError::TooMany)
    );
    let nobody = galaxy_member(&finance, Principal::User(UserId::new()), "owner");
    assert_eq!(
        store.insert_galaxy(&finance, &nobody, 9).await,
        Err(StoreError::NotFound)
    );
    // A first member that does not own the galaxy.
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    for wrong in [
        galaxy_member(&finance, gown, "admin"),
        galaxy_member(&finance, Principal::Group(team.id), "owner"),
        galaxy_member(&analytics, gown, "owner"),
    ] {
        let answer = store.insert_galaxy(&finance, &wrong, 9).await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
    }
    // Its owner's row would begin at revision 0, which stands for none.
    let mut unborn = finance.clone();
    unborn.control_revision = 0;
    let answer = store.insert_galaxy(&unborn, &first, 9).await;
    assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
    assert_eq!(store.galaxy(finance.id).await.unwrap(), None);
    assert_eq!(store.galaxy_members(finance.id).await.unwrap(), []);

    store.insert_galaxy(&finance, &first, 2).await.unwrap();
    assert_eq!(store.list_galaxies().await.unwrap(), [analytics, finance]);
}

/// What a galaxy shows is changed at the revision read. A galaxy with a
/// space or a volume, of whatever state, is not deleted.
pub async fn a_galaxy_is_changed_and_deleted_at_the_revision_read(store: &HubStore) {
    let gown = account(store, "gown").await;
    let analytics = galaxy_of(store, "analytics", gown).await;
    let mut edit = analytics.clone();
    edit.title = "Analytics".to_owned();
    edit.description = "The team".to_owned();
    edit.settings.later = [("inherit".to_owned(), true.into())].into();
    edit.bounds.volume_quota = 5;
    edit.updated_at = T0 + 1;
    // Neither of the two is written by an edit.
    edit.name = "finance".parse().unwrap();
    edit.control_revision = 77;
    let want = Galaxy {
        name: analytics.name.clone(),
        control_revision: 1,
        revision: 2,
        ..edit.clone()
    };
    assert_eq!(store.update_galaxy(&edit).await.unwrap(), want);
    assert_eq!(store.galaxy(analytics.id).await.unwrap(), Some(want));
    assert_eq!(store.update_galaxy(&edit).await, Err(StoreError::Conflict));
    assert_eq!(
        store.update_galaxy(&galaxy("nothing")).await,
        Err(StoreError::NotFound)
    );

    let none = GalaxyCounts::default();
    assert_eq!(store.galaxy_counts(analytics.id).await.unwrap(), none);
    for (name, state) in [("shared", "ready"), ("old", "deleting")] {
        testing_galaxies::insert_raw_volume(store, analytics.id, name, state, 40)
            .await
            .unwrap();
    }
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let finance = galaxy_of(store, "finance", gown).await;
    let ingest = space("ingest", &ada);
    store.insert_space(&ingest).await.unwrap();
    testing_galaxies::give_to_galaxy(store, ingest.id, finance.id)
        .await
        .unwrap();
    assert_eq!(
        store.galaxy_counts(analytics.id).await.unwrap(),
        GalaxyCounts {
            volumes: 2,
            quota_used: 80,
            ..none
        }
    );
    assert_eq!(
        store.galaxy_counts(finance.id).await.unwrap(),
        GalaxyCounts { spaces: 1, ..none }
    );
    for (id, revision) in [(analytics.id, 2), (finance.id, 1)] {
        assert_eq!(
            store.delete_galaxy(id, revision).await,
            Err(StoreError::InUse)
        );
        assert_eq!(store.galaxy_members(id).await.unwrap().len(), 1);
    }

    let empty = galaxy_of(store, "empty", gown).await;
    assert_eq!(
        store.delete_galaxy(empty.id, 2).await,
        Err(StoreError::Conflict)
    );
    store.delete_galaxy(empty.id, 1).await.unwrap();
    assert_eq!(store.galaxy(empty.id).await.unwrap(), None);
    assert_eq!(store.galaxy_members(empty.id).await.unwrap(), []);
    let roles = store.galaxy_roles_of_user(user_id(gown)).await.unwrap();
    assert!(roles.iter().all(|(id, _)| *id != empty.id), "{roles:?}");
    // Gone already: success.
    store.delete_galaxy(empty.id, 1).await.unwrap();
}

/// No space's name and no alias begins with a galaxy's name and `--`,
/// whichever of the two comes first (GX-77).
pub async fn the_prefix_of_a_galaxys_addresses_is_kept_free(store: &HubStore) {
    let taken = StoreError::AddressTaken;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let ada_is = Principal::User(ada.id);
    let first = space("analytics--x", &ada);
    store.insert_space(&first).await.unwrap();
    let analytics = galaxy("analytics");
    let owner = galaxy_member(&analytics, ada_is, "owner");
    assert_eq!(
        store.insert_galaxy(&analytics, &owner, 9).await,
        Err(taken.clone())
    );
    assert_eq!(store.galaxy(analytics.id).await.unwrap(), None);
    store.delete_space(first.id, first.revision).await.unwrap();

    // An alias holds the prefix as a name does; a custom domain is no
    // label of the Hub's own domain.
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let old = alias(&sales, "analytics--old");
    store.insert_address(&old, 9).await.unwrap();
    store
        .insert_address(&domain(&sales, "analytics--x.example.com"), 9)
        .await
        .unwrap();
    assert_eq!(
        store.insert_galaxy(&analytics, &owner, 9).await,
        Err(taken.clone())
    );
    store
        .delete_address(sales.id, "analytics--old", T0)
        .await
        .unwrap();
    // Neither of these begins with `analytics--`.
    for name in ["analytics-z", "analytics2--x", "my-analytics--x"] {
        store.insert_space(&space(name, &ada)).await.unwrap();
    }
    store.insert_galaxy(&analytics, &owner, 9).await.unwrap();

    let refused = space("analytics--y", &ada);
    assert_eq!(store.insert_space(&refused).await, Err(taken.clone()));
    assert_eq!(store.space(refused.id).await.unwrap(), None);
    for value in ["analytics--y", "analytics--y--z"] {
        assert_eq!(
            store.insert_address(&alias(&sales, value), 9).await,
            Err(taken.clone())
        );
        assert_eq!(store.address_by_value(value).await.unwrap(), None);
    }
    store
        .insert_space(&space("analytics-y", &ada))
        .await
        .unwrap();
    for value in ["analytics", "finance--y"] {
        let added = store.insert_address(&alias(&sales, value), 9).await;
        assert_eq!(added, Ok(crate::model::AddressAdded::Added), "{value}");
    }
    store
        .insert_address(&domain(&sales, "analytics--y.example.com"), 9)
        .await
        .unwrap();

    // A node of an older release writes such names and aliases beside a
    // galaxy; they are found. `finance--y` is an alias from above.
    store
        .insert_space(&space("finance--b", &ada))
        .await
        .unwrap();
    let found = store.names_with_a_galaxys_prefix().await.unwrap();
    assert_eq!(found, Vec::<String>::new());
    let finance = GalaxyId::new();
    crate::testing_galaxies::insert_galaxy(store, finance, "finance")
        .await
        .unwrap();
    let found = store.names_with_a_galaxys_prefix().await.unwrap();
    assert_eq!(found, ["finance--b", "finance--y"]);
}

/// The last enabled account that holds `owner` directly is neither demoted
/// nor removed. A group and a disabled account do not count (GX-15).
pub async fn the_last_direct_owner_stays(store: &HubStore) {
    let last = StoreError::LastOwner;
    let (gown, gadm) = (account(store, "gown").await, account(store, "gadm").await);
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    let team = Principal::Group(team.id);
    let analytics = galaxy_of(store, "analytics", gown).await;
    // An owner of another galaxy does not count here.
    galaxy_of(store, "finance", gadm).await;
    let stays = async |why: &str| {
        let before = (
            who(store, &analytics).await,
            control(store, &analytics).await,
        );
        assert_eq!(
            give(store, &analytics, gown, "admin").await,
            Err(last.clone()),
            "{why}"
        );
        assert_eq!(
            take(store, &analytics, gown).await,
            Err(last.clone()),
            "{why}"
        );
        let after = (
            who(store, &analytics).await,
            control(store, &analytics).await,
        );
        assert_eq!(after, before, "{why}");
    };
    stays("alone").await;
    give(store, &analytics, gadm, "admin").await.unwrap();
    let of_team = give(store, &analytics, team, "owner").await.unwrap();
    assert!(!of_team.direct_owner);
    stays("a group is an owner").await;

    let made = give(store, &analytics, gadm, "owner").await.unwrap();
    assert!(made.direct_owner);
    let mut disabled = store.user(user_id(gadm)).await.unwrap().unwrap();
    disabled.disabled = true;
    let disabled = store.update_user(&disabled).await.unwrap();
    stays("the other owner is disabled").await;
    assert_eq!(
        store.ownerless_galaxies().await.unwrap(),
        [(
            store.galaxy_by_name("finance").await.unwrap().unwrap().id,
            "finance".parse().unwrap()
        )]
    );
    // Who does not count goes at once.
    assert!(take(store, &analytics, gadm).await.unwrap());
    give(store, &analytics, gadm, "owner").await.unwrap();

    let enabled = User {
        disabled: false,
        ..disabled
    };
    store.update_user(&enabled).await.unwrap();
    assert_eq!(store.ownerless_galaxies().await.unwrap(), []);
    let demoted = give(store, &analytics, gown, "admin").await.unwrap();
    assert!(!demoted.direct_owner);
    assert_eq!(take(store, &analytics, gadm).await, Err(last));
}

/// The members' rows of an account or a group go with it, and the answer
/// names the galaxies that lost their last owner.
pub async fn members_go_with_their_account_or_group(store: &HubStore) {
    let (gown, gadm) = (account(store, "gown").await, account(store, "gadm").await);
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    store
        .add_group_member(team.id, user_id(gadm), T0)
        .await
        .unwrap();
    let as_team = Principal::Group(team.id);
    // By name in the answer, not by the order they were made in.
    let finance = galaxy_of(store, "finance", gown).await;
    let analytics = galaxy_of(store, "analytics", gown).await;
    let shared = galaxy_of(store, "shared", gown).await;
    let other = galaxy_of(store, "other", gadm).await;
    give(store, &shared, gadm, "owner").await.unwrap();
    give(store, &analytics, as_team, "owner").await.unwrap();
    give(store, &analytics, gadm, "publisher").await.unwrap();
    let mut roles = [
        (analytics.id, "owner".to_owned()),
        (analytics.id, "publisher".to_owned()),
        (other.id, "owner".to_owned()),
        (shared.id, "owner".to_owned()),
    ];
    roles.sort();
    assert_eq!(
        store.galaxy_roles_of_user(user_id(gadm)).await.unwrap(),
        roles
    );

    let team_holds = async || store.galaxy_roles_of_group(team.id).await.unwrap();
    let mut in_two = [
        (analytics.id, "owner".to_owned()),
        (finance.id, "member".to_owned()),
    ];
    in_two.sort();
    give(store, &finance, as_team, "member").await.unwrap();
    assert_eq!(team_holds().await, in_two);
    take(store, &finance, as_team).await.unwrap();
    assert_eq!(team_holds().await, [(analytics.id, "owner".to_owned())]);

    // A refused delete changes nothing.
    assert_eq!(
        store.delete_user(user_id(gown), 9).await,
        Err(StoreError::Conflict)
    );
    let mut before = Vec::new();
    for of in [&finance, &analytics, &shared, &other] {
        before.push(control(store, of).await);
    }
    let lost = store.delete_user(user_id(gown), 1).await.unwrap();
    assert_eq!(
        lost,
        [
            (analytics.id, analytics.name.clone()),
            (finance.id, finance.name.clone())
        ]
    );
    assert_eq!(store.ownerless_galaxies().await.unwrap(), lost);
    let rows = async |of| {
        testing_galaxies::count_raw_members(store, of)
            .await
            .unwrap()
    };
    assert_eq!((rows(gown).await, rows(gadm).await), (0, 3));
    assert_eq!(who(store, &finance).await, []);
    assert_eq!(
        who(store, &analytics).await,
        [
            (gadm, "publisher".to_owned()),
            (as_team, "owner".to_owned())
        ]
    );
    assert_eq!(who(store, &shared).await, [(gadm, "owner".to_owned())]);
    let mut moved = Vec::new();
    for (of, before) in [&finance, &analytics, &shared, &other].iter().zip(&before) {
        moved.push(control(store, of).await - before);
    }
    assert_eq!(moved, [1, 1, 1, 0]);

    // A group is no direct owner, so none is lost with it.
    let before = control(store, &analytics).await;
    assert_eq!(store.delete_group(team.id, 1).await.unwrap(), []);
    assert_eq!(control(store, &analytics).await, before + 1);
    assert_eq!(rows(as_team).await, 0);
    assert_eq!(team_holds().await, []);
    assert_eq!(
        who(store, &analytics).await,
        [(gadm, "publisher".to_owned())]
    );
    // The delete that keeps an administrator is the same one.
    let mut lost = store
        .delete_user_keeping_an_admin(user_id(gadm), 1)
        .await
        .unwrap();
    lost.sort();
    let mut want = [(other.id, other.name), (shared.id, shared.name)];
    want.sort();
    assert_eq!(lost, want);
    // Gone already: nothing is lost by it.
    assert_eq!(store.delete_user(user_id(gown), 1).await.unwrap(), []);
    assert_eq!(store.delete_group(team.id, 1).await.unwrap(), []);
}

/// Every change of the members of a galaxy, and of a galaxy role where it
/// is held, moves its control revision by one (GX-62).
pub async fn a_change_of_control_moves_the_control_revision(store: &HubStore) {
    let (gown, gadm) = (account(store, "gown").await, account(store, "gadm").await);
    let analytics = galaxy_of(store, "analytics", gown).await;
    let finance = galaxy_of(store, "finance", gown).await;
    assert_eq!(control(store, &analytics).await, 1);
    let made = give(store, &analytics, gadm, "admin").await.unwrap();
    // The first revision is the galaxy's control revision.
    assert_eq!((made.role.as_str(), made.revision), ("admin", 2));
    assert_eq!(control(store, &analytics).await, 2);

    // Another role: the same row, one further.
    let mut other = galaxy_member(&analytics, gadm, "publisher");
    other.updated_at = T0 + 5;
    let changed = store.put_galaxy_member(&other, 2, 1).await.unwrap();
    assert_eq!(
        changed,
        GalaxyMember {
            role: "publisher".to_owned(),
            revision: 3,
            updated_at: T0 + 5,
            ..made
        }
    );
    assert_eq!(control(store, &analytics).await, 3);
    let read = store.galaxy_members(analytics.id).await.unwrap();
    assert!(read.contains(&changed) && read.len() == 2, "{read:?}");
    // The role it has already: nothing is written.
    assert_eq!(
        give(store, &analytics, gadm, "publisher").await.unwrap(),
        changed
    );
    assert_eq!(control(store, &analytics).await, 3);

    // An edit of a role moves it where the role is held, and only there.
    give(store, &analytics, gadm, "admin").await.unwrap();
    let mut admin = store
        .role(RoleKind::Galaxy, "admin")
        .await
        .unwrap()
        .unwrap();
    admin.permissions = RolePerms::Set(PermSet::of(&[Perm::GalaxyOpen]));
    admin.space_role = Some("viewer".to_owned());
    admin.updated_at = T0 + 6;
    let written = store.update_role(&admin).await.unwrap();
    assert_eq!(control(store, &analytics).await, 5);
    assert_eq!(control(store, &finance).await, 1);
    let read = store
        .role(RoleKind::Galaxy, "admin")
        .await
        .unwrap()
        .unwrap();
    admin.revision = written.revision;
    assert_eq!(read, admin);
    // What a galaxy role gives in the spaces is its space role: when that
    // one's permissions change, the revision moves wherever an account or a
    // group holds such a galaxy role, and only there.
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    let shared = galaxy_of(store, "shared", gown).await;
    give(store, &shared, Principal::Group(team.id), "admin")
        .await
        .unwrap();
    let now = async || {
        [
            control(store, &analytics).await,
            control(store, &shared).await,
            control(store, &finance).await,
        ]
    };
    assert_eq!(now().await, [5, 2, 1]);
    let change = async |key: &str, change: &dyn Fn(&mut RoleRow)| {
        let mut role = store.role(RoleKind::Space, key).await.unwrap().unwrap();
        change(&mut role);
        store.update_role(&role).await.unwrap();
    };
    let wider = |role: &mut RoleRow| {
        role.permissions = RolePerms::Set(PermSet::of(&[Perm::SpaceOpen, Perm::SpaceDeploy]));
    };
    // Other words, and the same permissions: nobody controls more or less.
    change("viewer", &|role| role.description = "Who looks.".to_owned()).await;
    assert_eq!(now().await, [5, 2, 1]);
    change("viewer", &wider).await;
    assert_eq!(now().await, [6, 3, 1]);
    change("viewer", &|role| {
        role.permissions = RolePerms::Set(PermSet::of(&[Perm::SpaceOpen]));
    })
    .await;
    assert_eq!(now().await, [7, 4, 1]);
    // A space role that no galaxy role held there gives.
    change("collaborator", &wider).await;
    assert_eq!(now().await, [7, 4, 1]);

    let remove = async || {
        // Four is the revision of the member's third role.
        store
            .delete_galaxy_member(analytics.id, gadm, 4, T0 + 7)
            .await
    };
    assert_eq!(remove().await, Ok(true));
    assert_eq!(control(store, &analytics).await, 8);
    assert_eq!(remove().await, Ok(false));
    assert_eq!(control(store, &analytics).await, 8);
    // What an edit of the galaxy compares did not move.
    let read = store.galaxy(analytics.id).await.unwrap().unwrap();
    assert_eq!((read.revision, read.updated_at), (1, T0 + 7));
    assert_eq!(control(store, &finance).await, 1);
}

/// A member is an account or a group that exists, with a galaxy role that
/// exists and has not changed since it was read; and a galaxy has a limit.
pub async fn a_member_is_a_principal_and_a_role_that_exist(store: &HubStore) {
    let (gown, gmem) = (account(store, "gown").await, account(store, "gmem").await);
    let analytics = galaxy_of(store, "analytics", gown).await;
    let refused = async |member: GalaxyMember, revision: i64| {
        store
            .put_galaxy_member(&member, 0, revision)
            .await
            .unwrap_err()
    };
    let new = |principal, role| galaxy_member(&analytics, principal, role);
    let nobody = [
        Principal::User(UserId::new()),
        Principal::Group(openseat_types::id::GroupId::new()),
        // The id of a user is not the one of a group.
        Principal::Group(user_id(gmem).to_string().parse().unwrap()),
    ];
    for principal in nobody {
        let why = refused(new(principal, "member"), 1).await;
        assert_eq!(why, StoreError::NotFound, "{principal:?}");
    }
    for role in ["viewer", "nothing"] {
        assert_eq!(refused(new(gmem, role), 1).await, StoreError::NotFound);
    }
    assert_eq!(refused(new(gmem, "member"), 2).await, StoreError::Conflict);
    let elsewhere = galaxy_member(&galaxy("nothing"), gmem, "member");
    assert_eq!(refused(elsewhere, 1).await, StoreError::NotFound);
    let gone = take(store, &galaxy("nothing"), gmem).await;
    assert_eq!(gone, Ok(false));
    assert_eq!(control(store, &analytics).await, 1);

    // The store says who is a direct owner, not the caller.
    let mut claims = new(gmem, "member");
    claims.direct_owner = true;
    let stored = store.put_galaxy_member(&claims, 0, 1).await.unwrap();
    assert!(!stored.direct_owner);

    let full = openseat_types::galaxies::MAX_GALAXY_MEMBERS as usize;
    for n in 2..full {
        let member = group(&format!("crowd-{n}"));
        store.insert_group(&member).await.unwrap();
        let member = Principal::Group(member.id);
        testing_galaxies::write_member(store, analytics.id, member, Some("member"))
            .await
            .unwrap();
    }
    // Rows of nobody take no place.
    for principal in &nobody[..2] {
        testing_galaxies::write_member(store, analytics.id, *principal, Some("member"))
            .await
            .unwrap();
    }
    let gpub = account(store, "gpub").await;
    let store_members = async || store.galaxy_members(analytics.id).await.unwrap().len();
    assert_eq!(store_members().await, full);
    assert_eq!(refused(new(gpub, "member"), 1).await, StoreError::TooMany);
    // One that is in it already changes its role.
    give(store, &analytics, gmem, "publisher").await.unwrap();
    take(store, &analytics, gmem).await.unwrap();
    give(store, &analytics, gpub, "member").await.unwrap();
    assert_eq!(store_members().await, full);
}

/// A galaxy role is made and changed as any other: with permissions of a
/// galaxy, no reach, and a space role that exists, or none.
pub async fn a_galaxy_role_has_the_shape_of_the_design(store: &HubStore) {
    const KEY: &str = super::roles::K2;
    let role = |perms: &[Perm]| super::roles::custom(RoleKind::Galaxy, KEY, "steward", perms);
    let good = role(&[Perm::GalaxyOpen]);
    let gives = |space_role: &str| RoleRow {
        space_role: Some(space_role.to_owned()),
        ..good.clone()
    };
    for wrong in [
        role(&[Perm::SpaceOpen]),
        RoleRow {
            permissions: RolePerms::All,
            ..good.clone()
        },
        RoleRow {
            reach: Some("viewer".to_owned()),
            ..good.clone()
        },
        RoleRow {
            every_space: Some("viewer".to_owned()),
            ..good.clone()
        },
    ] {
        let answer = store.insert_role(&wrong).await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
    }
    // Neither `*`, a role that is not there, nor one of another kind.
    for key in ["*", "nothing", "publisher"] {
        assert_eq!(
            store.insert_role(&gives(key)).await,
            Err(StoreError::InUse),
            "{key}"
        );
    }
    assert_eq!(store.role(RoleKind::Galaxy, KEY).await.unwrap(), None);

    store.insert_role(&gives("viewer")).await.unwrap();
    let stored = store.role(RoleKind::Galaxy, KEY).await.unwrap().unwrap();
    assert_eq!(
        stored,
        RoleRow {
            revision: 1,
            ..gives("viewer")
        }
    );
    // It names the space role, so that shows it and is not deleted.
    let used = store.role_use(RoleKind::Space, "viewer").await.unwrap();
    let names = (RoleKind::Galaxy, KEY.to_owned());
    assert!(used.named_by.contains(&names), "{used:?}");
    let change = |space_role: Option<&str>| RoleRow {
        space_role: space_role.map(str::to_owned),
        ..stored.clone()
    };
    assert_eq!(
        store.update_role(&change(Some("nothing"))).await,
        Err(StoreError::InUse)
    );
    store.update_role(&change(None)).await.unwrap();
    let read = store.role(RoleKind::Galaxy, KEY).await.unwrap().unwrap();
    assert_eq!((read.space_role, read.revision), (None, 2));
    // The role of the owners is locked.
    let owner = store.role(RoleKind::Galaxy, "owner").await.unwrap();
    let answer = store.update_role(&owner.unwrap()).await;
    assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
}

/// A galaxy role that members hold is deleted only with a replacement,
/// which they then hold. The tokens that name it go with it.
pub async fn a_galaxy_role_in_use_is_not_deleted(store: &HubStore) {
    use super::roles::{K2, K4};
    let (gown, gadm) = (account(store, "gown").await, account(store, "gadm").await);
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    let team = Principal::Group(team.id);
    let analytics = galaxy_of(store, "analytics", gown).await;
    let finance = galaxy_of(store, "finance", gown).await;
    let other = galaxy_of(store, "other", gown).await;
    for (key, name) in [(K2, "steward"), (K4, "keeper")] {
        let made = super::roles::custom(RoleKind::Galaxy, key, name, &[Perm::GalaxyOpen]);
        store.insert_role(&made).await.unwrap();
    }
    give(store, &analytics, gadm, K2).await.unwrap();
    give(store, &analytics, team, K2).await.unwrap();
    give(store, &finance, gadm, K2).await.unwrap();
    give(store, &other, gadm, K4).await.unwrap();
    let used = |members, galaxies| RoleUse {
        members,
        galaxies,
        ..RoleUse::default()
    };
    let use_of = async |key| store.role_use(RoleKind::Galaxy, key).await.unwrap();
    assert_eq!(use_of(K2).await, used(3, 2));
    assert_eq!(use_of("owner").await, used(3, 3));

    let gadm_row = store.user(user_id(gadm)).await.unwrap().unwrap();
    let mut names = token(&gadm_row, "names-it");
    names.scopes = vec![format!("galaxy-role:{K2}")];
    store.insert_token(&names).await.unwrap();
    let mut missing = token(&gadm_row, "names-nothing");
    missing.scopes = vec![format!("galaxy-role:{}", super::roles::crowd_key(1))];
    assert_eq!(
        store.insert_token(&missing).await,
        Err(StoreError::NotFound)
    );
    let of_role = store
        .tokens_of_role(RoleKind::Galaxy, K2, T0, 9)
        .await
        .unwrap();
    assert_eq!(of_role, (vec![names.clone()], 1));

    let delete = async |with| {
        store
            .delete_role(RoleKind::Galaxy, K2, 1, with, T0 + 1)
            .await
    };
    assert_eq!(delete(None).await, Err(StoreError::InUse));
    // A replacement is another role of the kind.
    for with in [K2, "viewer"] {
        assert_eq!(delete(Some(with)).await, Err(StoreError::NotFound));
    }
    assert_eq!(use_of(K2).await, used(3, 2));
    let before = [
        control(store, &analytics).await,
        control(store, &finance).await,
        control(store, &other).await,
    ];
    let read = store.galaxy_members(analytics.id).await.unwrap();
    let done = delete(Some("owner")).await.unwrap();
    assert_eq!(done.revoked, [names]);
    assert_eq!(store.role(RoleKind::Galaxy, K2).await.unwrap(), None);
    assert_eq!(use_of(K2).await, used(0, 0));
    assert_eq!(use_of("owner").await, used(6, 3));
    let members = store.galaxy_members(analytics.id).await.unwrap();
    for member in &members {
        let is_user = matches!(member.principal, Principal::User(_));
        assert_eq!(member.role, "owner");
        assert_eq!(member.direct_owner, is_user, "{member:?}");
        let moved = member.principal != gown;
        let was = read.iter().find(|m| m.id == member.id).unwrap().revision;
        let want = if moved { (was + 1, T0 + 1) } else { (1, T0) };
        assert_eq!((member.revision, member.updated_at), want, "{member:?}");
    }
    let after = [
        control(store, &analytics).await,
        control(store, &finance).await,
        control(store, &other).await,
    ];
    assert_eq!(after, [before[0] + 1, before[1] + 1, before[2]]);
    // One that nobody holds is deleted without a replacement.
    take(store, &other, gadm).await.unwrap();
    store
        .delete_role(RoleKind::Galaxy, K4, 1, None, T0)
        .await
        .unwrap();
    assert_eq!(store.role(RoleKind::Galaxy, K4).await.unwrap(), None);
}

/// A release that knows no members deletes an account and leaves its rows:
/// they are nobody's, and no owner is counted by them.
pub async fn the_row_of_an_account_that_is_gone_is_nobody(store: &HubStore) {
    let gown = account(store, "gown").await;
    let analytics = galaxy_of(store, "analytics", gown).await;
    let gone = Principal::User(UserId::new());
    let no_group = openseat_types::id::GroupId::new();
    for principal in [gone, Principal::Group(no_group)] {
        testing_galaxies::write_member(store, analytics.id, principal, Some("owner"))
            .await
            .unwrap();
    }
    assert_eq!(who(store, &analytics).await, [(gown, "owner".to_owned())]);
    let used = store.role_use(RoleKind::Galaxy, "owner").await.unwrap();
    assert_eq!((used.members, used.galaxies), (1, 1));
    assert_eq!(store.galaxy_roles_of_user(user_id(gone)).await.unwrap(), []);
    assert_eq!(store.galaxy_roles_of_group(no_group).await.unwrap(), []);
    assert_eq!(
        take(store, &analytics, gown).await,
        Err(StoreError::LastOwner)
    );
    let lost = store.delete_user(user_id(gown), 1).await.unwrap();
    assert_eq!(lost, [(analytics.id, analytics.name.clone())]);
    assert_eq!(store.ownerless_galaxies().await.unwrap(), lost);
    // They do not keep the galaxy.
    store.delete_galaxy(analytics.id, 1).await.unwrap();
    assert_eq!(store.galaxy(analytics.id).await.unwrap(), None);
}

/// A member is made, changed and removed at the revision read of it: what
/// was read before another change writes nothing, and a member that was
/// removed is not brought back.
pub async fn a_member_changes_at_the_revision_read(store: &HubStore) {
    let conflict = StoreError::Conflict;
    let (gown, gmem) = (account(store, "gown").await, account(store, "gmem").await);
    let analytics = galaxy_of(store, "analytics", gown).await;
    let put = async |role: &str, expected: i64| {
        let member = galaxy_member(&analytics, gmem, role);
        let written = store.put_galaxy_member(&member, expected, 1).await;
        written.map(|m| m.revision)
    };
    let remove = async |expected: i64| {
        store
            .delete_galaxy_member(analytics.id, gmem, expected, T0)
            .await
    };
    let state = async || {
        (
            who(store, &analytics).await,
            control(store, &analytics).await,
        )
    };
    // There is none to change; to remove none is no conflict.
    assert_eq!(put("member", 1).await, Err(conflict.clone()));
    assert_eq!(remove(1).await, Ok(false));

    let first = put("member", 0).await.unwrap();
    let before = state().await;
    // One is there, also with the role that is asked for.
    for role in ["publisher", "member"] {
        assert_eq!(put(role, 0).await, Err(conflict.clone()), "{role}");
    }
    let second = put("publisher", first).await.unwrap();
    assert_eq!(second, first + 1);
    let now = state().await;
    assert_ne!(now, before);
    for role in ["admin", "publisher"] {
        assert_eq!(put(role, first).await, Err(conflict.clone()), "{role}");
    }
    assert_eq!(remove(first).await, Err(conflict.clone()));
    assert_eq!(remove(0).await, Err(conflict.clone()));
    assert_eq!(state().await, now);

    // Removed meanwhile: a change does not bring it back.
    assert_eq!(remove(second).await, Ok(true));
    assert_eq!(put("admin", second).await, Err(conflict.clone()));
    assert_eq!(remove(second).await, Ok(false));
    assert_eq!(who(store, &analytics).await, [(gown, "owner".to_owned())]);

    // Added again: nothing read of the old row fits the new one, however
    // far the new one goes.
    let again = put("member", 0).await.unwrap();
    assert!(again > second, "{again} after {second}");
    for old in [first, second] {
        assert_eq!(put("admin", old).await, Err(conflict.clone()));
        assert_eq!(remove(old).await, Err(conflict.clone()));
    }
    // So too for one that was changed often before it was removed.
    let mut last = again;
    for role in ["admin", "publisher", "member"] {
        last = put(role, last).await.unwrap();
    }
    assert_eq!(remove(last).await, Ok(true));
    assert!(put("member", 0).await.unwrap() > last);
}

/// A space of the galaxy, not stored.
fn space_in(of: &Galaxy, name: &str) -> Space {
    Space {
        owner: Owner::Galaxy(of.id),
        ..space(name, &user("nobody"))
    }
}

/// The galaxy `analytics` with this first owner and this `max_spaces`.
async fn bounded(store: &HubStore, owner: UserId, max: u32) -> Galaxy {
    let made = galaxy_of(store, "analytics", Principal::User(owner)).await;
    let mut to = made.clone();
    to.bounds.max_spaces = max;
    store.update_galaxy(&to).await.unwrap()
}

fn offer_of(space: &Space, to: UserId, by: UserId, at: Millis) -> SpaceOffer {
    SpaceOffer {
        space_id: space.id,
        created_at: at,
        updated_at: at,
        revision: 1,
        to_user: to,
        by_user: by,
        expires_at: at + OFFER_LASTS_MS,
    }
}

fn bound_rule(space: &Space, user: UserId, at: Millis) -> AccessRule {
    AccessRule {
        created_at: at,
        galaxy_bound: true,
        ..rule(space, Principal::User(user), SpaceRole::Collaborator)
    }
}

fn item(name: &str) -> Option<External> {
    Some(External {
        name: name.to_owned(),
        id: 0,
    })
}

/// A space made in a galaxy is stored with its address and its creator's
/// bound rule, or nothing of it is.
pub async fn a_space_is_made_in_a_galaxy(store: &HubStore) {
    let (gown, gpub) = (user("gown"), user("gpub"));
    for u in [&gown, &gpub] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = bounded(store, gown.id, 2).await;
    let finance = galaxy_of(store, "finance", Principal::User(gown.id)).await;
    let ingest = Space {
        external: item("Report"),
        ..space_in(&analytics, "ingest")
    };
    // Twice: the second is the first again, and is not refused at the bound.
    let other = space_in(&analytics, "board");
    store.insert_space_in_galaxy(&other, gown.id).await.unwrap();
    for _ in 0..2 {
        store
            .insert_space_in_galaxy(&ingest, gpub.id)
            .await
            .unwrap();
    }
    let stored = store.space(ingest.id).await.unwrap().unwrap();
    let number = stored.external.as_ref().unwrap().id;
    assert!(number > 0);
    assert_eq!(
        stored,
        Space {
            external: Some(External {
                name: "Report".to_owned(),
                id: number
            }),
            ..ingest.clone()
        }
    );
    assert_eq!(
        store.list_access_rules(ingest.id).await.unwrap(),
        [bound_rule(&ingest, gpub.id, T0)]
    );
    let addresses = store.addresses_of_space(ingest.id).await.unwrap();
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].value, "ingest");
    assert_eq!(store.galaxy_counts(analytics.id).await.unwrap().spaces, 2);

    // Each refusal, and nothing stored for it.
    let gone = galaxy("gone");
    let personal = space("mine", &gpub);
    let unknown = Space {
        owner: Owner::Unknown,
        ..space("odd", &gpub)
    };
    let twice = Space {
        external: item("Report"),
        ..space_in(&finance, "one")
    };
    // A Connect name is one owner's: finance and an account have theirs.
    store.insert_space_in_galaxy(&twice, gpub.id).await.unwrap();
    let of_gpub = Space {
        external: item("Report"),
        ..space("two", &gpub)
    };
    store.insert_space(&of_gpub).await.unwrap();
    let again = Space {
        external: item("Report"),
        ..space_in(&finance, "three")
    };
    let nobody = UserId::new();
    for (refused, creator, why) in [
        (space_in(&gone, "a"), gpub.id, StoreError::NotFound),
        (space_in(&finance, "b"), nobody, StoreError::NotFound),
        (again, gpub.id, StoreError::ExternalNameTaken),
        (space_in(&finance, "ingest"), gpub.id, StoreError::NameTaken),
        // The addresses of a galaxy's spaces begin so, in its own too.
        (
            space_in(&finance, "finance--c"),
            gpub.id,
            StoreError::AddressTaken,
        ),
        (
            space_in(&finance, "analytics--c"),
            gpub.id,
            StoreError::AddressTaken,
        ),
    ] {
        let name = refused.name.clone();
        let answer = store.insert_space_in_galaxy(&refused, creator).await;
        assert_eq!(answer, Err(why), "{name}");
        assert_eq!(store.space(refused.id).await.unwrap(), None, "{name}");
        assert_eq!(store.list_access_rules(refused.id).await.unwrap(), []);
    }
    for refused in [personal, unknown] {
        let answer = store.insert_space_in_galaxy(&refused, gpub.id).await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
        assert_eq!(store.space(refused.id).await.unwrap(), None);
    }
    assert_eq!(store.galaxy_counts(finance.id).await.unwrap().spaces, 1);
}

/// What the move test looks at beside [`everything`].
async fn of_a_move(store: &HubStore, of: &Full) -> String {
    let id = of.space.id;
    format!(
        "{}\n{:?}",
        everything(store, of).await,
        (
            store.notify_rows(id).await.unwrap(),
            store.offer(id).await.unwrap(),
            testing_galaxies::raw_mounts(store, id).await.unwrap(),
        )
    )
}

/// The approval of its owner, and a message that waits, for a space made by
/// [`full`], and what is approved.
async fn approved_and_waiting(store: &HubStore, of: &Full, by: UserId) {
    let id = of.space.id;
    let approved = Approved {
        settings: Some("digest".to_owned()),
        by: Some(by),
        backend: Some("containers".to_owned()),
        ..Approved::default()
    };
    store.set_approved(id, &approved, T0).await.unwrap();
    waiting(store, id).await;
}

async fn waiting(store: &HubStore, space: SpaceId) {
    let put = store
        .enqueue_notify(space, "run.ended", "{}", T0, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    assert!(put.written);
}

/// Whether the content session with this hash is there.
async fn open(store: &HubStore, hash: &str) -> bool {
    store.content_session_by_hash(hash).await.unwrap().is_some()
}

async fn wanted(store: &HubStore, space: SpaceId) -> i64 {
    store.wanted_of(&[space]).await.unwrap()[0].1
}

/// A space moves into a galaxy and out by an offer: what was given or
/// approved under the former owner ends, in one transaction with the owner.
pub async fn a_space_moves_in_and_out(store: &HubStore) {
    let (ada, gown, bob) = (user("ada"), user("gown"), user("bob"));
    for u in [&ada, &gown, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(gown.id)).await;
    let sales = full(store, &ada, "sales").await;
    let beside = full(store, &ada, "beside").await;
    let id = sales.space.id;
    approved_and_waiting(store, &sales, ada.id).await;
    let kept = rule(&sales.space, Principal::User(bob.id), SpaceRole::Viewer);
    store.put_access_rule(&kept).await.unwrap();
    let (is, others) = (sales.space.revision, everything(store, &beside).await);
    let signed_in = super::session(&bob, "bobs");
    store.insert_session(&signed_in).await.unwrap();
    for (of, hash) in [(&sales, "in"), (&beside, "beside")] {
        let content = super::content_session(store, &signed_in, &of.space, hash).await;
        store.insert_content_session(&content).await.unwrap();
    }

    let before = of_a_move(store, &sales).await;
    let into = MoveTo::Galaxy(analytics.id);
    for wrong in [is - 1, is + 1] {
        assert_eq!(
            store
                .move_space(id, wrong, into, T0 + 9, &move_events(id))
                .await,
            Err(StoreError::Conflict)
        );
    }
    assert_eq!(of_a_move(store, &sales).await, before);

    // The events are written with the move, and only then.
    let said = |space, kind: &'static str| async move {
        let events = store.list_events(Some(space), None, 100).await.unwrap();
        events.iter().filter(|event| event.kind == kind).count()
    };
    assert_eq!(said(id, "space.owner_changed").await, 0);

    // In. The former owner had a rule of its own, which gives less.
    let was_wanted = wanted(store, id).await;
    let moved = store
        .move_space(id, is, into, T0 + 9, &move_events(id))
        .await
        .unwrap();
    let now = Space {
        owner: Owner::Galaxy(analytics.id),
        revision: is + 1,
        updated_at: T0 + 9,
        ..sales.space.clone()
    };
    assert_eq!(
        moved,
        MovedSpace {
            space: now.clone(),
            from: Owner::User(ada.id),
            ended_grants: 1,
            ended_mounts: Vec::new(),
            suspended: true,
        }
    );
    assert_eq!(store.space(id).await.unwrap(), Some(now.clone()));
    for kind in ["space.owner_changed", "notify.suspended"] {
        assert_eq!(said(id, kind).await, 1, "{kind}");
    }
    let quiet = space("quiet", &ada);
    store.insert_space(&quiet).await.unwrap();
    let events = move_events(quiet.id);
    let gone = store.move_space(quiet.id, 1, into, T0 + 9, &events).await;
    assert!(!gone.unwrap().suspended);
    let counts = (
        said(quiet.id, "space.owner_changed").await,
        said(quiet.id, "notify.suspended").await,
    );
    assert_eq!(counts, (1, 0), "a space without a notification");
    let mut rules = store.list_access_rules(id).await.unwrap();
    rules.sort_by_key(|r| r.galaxy_bound);
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0], kept);
    assert_eq!(
        (rules[1].principal, rules[1].role, rules[1].galaxy_bound),
        (Principal::User(ada.id), SpaceRole::Collaborator, true)
    );
    let ended = |space| {
        let store = &store;
        async move {
            let hub = store.space_hub(space).await.unwrap();
            assert_eq!(hub.approved, Approved::default());
            let notify = store.notify(space).await.unwrap().unwrap();
            assert_eq!(notify.suspended, Some(NotifySuspended::OwnerChanged));
            assert_eq!(store.notify_rows(space).await.unwrap(), []);
        }
    };
    ended(id).await;
    let left = store.grants_of_user(ada.id).await.unwrap();
    assert_eq!(left.len(), 1, "the grant for the other space stays");
    assert_eq!(left[0].space_id, beside.space.id);
    assert!(wanted(store, id).await > was_wanted);
    assert_eq!(store.attachments(id).await.unwrap().len(), 1);
    // Everyone's access is decided again.
    assert!(!open(store, "in").await);
    let content = super::content_session(store, &signed_in, &now, "out").await;
    store.insert_content_session(&content).await.unwrap();

    // It is the galaxy's now: a volume, a notification and a consent of its
    // own.
    let data = testing_galaxies::insert_raw_volume(store, analytics.id, "data", "ready", 40)
        .await
        .unwrap();
    testing_galaxies::insert_raw_mount(store, data, id, "/data")
        .await
        .unwrap();
    let set = store.notify(id).await.unwrap().unwrap();
    let again = super::notify::notify_of(&now, &gown);
    store
        .put_notify(&again, set.revision, NotifyWait::Reset)
        .await
        .unwrap();
    waiting(store, id).await;
    let grant = Grant {
        control_revision: Some(control(store, &analytics).await),
        ..grant_of(&ada, &now, &sales.integration)
    };
    store.put_grant(&grant).await.unwrap();

    // Out, by an offer.
    let offered = offer_of(&now, bob.id, gown.id, T0 + 20);
    store.put_offer(&offered).await.unwrap();
    let before = of_a_move(store, &sales).await;
    let out = MoveTo::Offered(bob.id);
    assert_eq!(
        store
            .move_space(id, now.revision + 1, out, T0 + 30, &move_events(id))
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(of_a_move(store, &sales).await, before);
    let was_wanted = wanted(store, id).await;
    let moved = store
        .move_space(id, now.revision, out, T0 + 30, &move_events(id))
        .await
        .unwrap();
    let then = Space {
        owner: Owner::User(bob.id),
        revision: now.revision + 1,
        updated_at: T0 + 30,
        ..now.clone()
    };
    assert_eq!(
        moved,
        MovedSpace {
            space: then.clone(),
            from: Owner::Galaxy(analytics.id),
            ended_grants: 1,
            ended_mounts: vec![data],
            suspended: true,
        }
    );
    assert_eq!(store.space(id).await.unwrap(), Some(then));
    assert_eq!(store.list_access_rules(id).await.unwrap(), [kept]);
    ended(id).await;
    assert_eq!(store.grants_of_user(ada.id).await.unwrap(), left);
    assert_eq!(store.offer(id).await.unwrap(), None);
    let mounts = testing_galaxies::raw_mounts(store, id).await.unwrap();
    assert!(mounts.is_empty(), "{mounts:?}");
    let counts = store.galaxy_counts(analytics.id).await.unwrap();
    assert_eq!((counts.spaces, counts.volumes), (1, 1));
    assert_eq!(said(id, "space.owner_changed").await, 2);
    assert!(wanted(store, id).await > was_wanted);
    assert!(!open(store, "out").await);
    assert!(open(store, "beside").await);
    // Accepted once: the offer went with the move.
    assert_eq!(
        store
            .move_space(id, now.revision + 1, out, T0 + 31, &move_events(id))
            .await
            .unwrap_err(),
        StoreError::NotFound
    );
    assert_eq!(everything(store, &beside).await, others);
}

/// The access of a space to its own state is given by its owner: it is off
/// after a move, into a galaxy and out of one, and stays on for the space
/// beside.
pub async fn self_access_ends_with_a_move(store: &HubStore) {
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(ada.id)).await;
    let (sales, beside) = (space("sales", &ada), space("beside", &ada));
    let id = sales.id;
    for space in [&sales, &beside] {
        store.insert_space(space).await.unwrap();
        store.set_self_access(space.id, true, T0).await.unwrap();
    }
    let on = |space| async move { store.space_hub(space).await.unwrap().self_access };
    for to in [MoveTo::Galaxy(analytics.id), MoveTo::Offered(bob.id)] {
        let now = store.space(id).await.unwrap().unwrap();
        if now.owner.galaxy().is_some() {
            store.set_self_access(id, true, T0 + 1).await.unwrap();
            let offer = offer_of(&now, bob.id, ada.id, T0 + 1);
            store.put_offer(&offer).await.unwrap();
        }
        assert!(on(id).await, "{to:?}");
        let events = move_events(id);
        let refused = store.move_space(id, 99, to, T0 + 2, &events).await;
        assert_eq!(refused, Err(StoreError::Conflict));
        assert!(on(id).await, "a refused move ends nothing: {to:?}");
        let revision = store.space(id).await.unwrap().unwrap().revision;
        let moved = store.move_space(id, revision, to, T0 + 2, &events).await;
        moved.unwrap();
        assert!(!on(id).await, "{to:?}");
    }
    assert!(on(beside.id).await);
}

/// What else refuses a move, each with every row as it was.
pub async fn a_move_that_cannot_be_is_refused(store: &HubStore) {
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(ada.id)).await;
    let finance = galaxy_of(store, "finance", Principal::User(ada.id)).await;
    let (sales, odd) = (
        full(store, &ada, "sales").await,
        full(store, &ada, "odd").await,
    );
    let read = |id| async move { store.space(id).await.unwrap().unwrap() };
    let nowhere = MoveTo::Galaxy(GalaxyId::new());
    let into = MoveTo::Galaxy(analytics.id);
    let is = sales.space.revision;
    let before = of_a_move(store, &sales).await;
    // Nobody offers what an account owns: whoever asks finds no offer.
    for (to, why) in [
        (nowhere, StoreError::NotFound),
        (MoveTo::Offered(bob.id), StoreError::NotFound),
        (MoveTo::Offered(ada.id), StoreError::NotFound),
    ] {
        assert_eq!(
            store
                .move_space(sales.space.id, is, to, T0 + 9, &move_events(sales.space.id))
                .await,
            Err(why)
        );
    }
    // A galaxy that is not there is told before a change of the space.
    assert_eq!(
        store
            .move_space(
                sales.space.id,
                is + 1,
                nowhere,
                T0 + 9,
                &move_events(sales.space.id)
            )
            .await,
        Err(StoreError::NotFound)
    );
    let offer = offer_of(&sales.space, bob.id, ada.id, T0);
    assert_eq!(store.put_offer(&offer).await, Err(StoreError::Conflict));
    assert_eq!(of_a_move(store, &sales).await, before);
    assert_eq!(
        store
            .move_space(SpaceId::new(), 1, into, T0, &move_events(SpaceId::new()))
            .await,
        Err(StoreError::NotFound)
    );
    testing_galaxies::write_owners(store, odd.space.id, None, None)
        .await
        .unwrap();
    let before = of_a_move(store, &odd).await;
    for to in [into, MoveTo::Offered(ada.id)] {
        assert_eq!(
            store
                .move_space(
                    odd.space.id,
                    odd.space.revision,
                    to,
                    T0 + 9,
                    &move_events(odd.space.id)
                )
                .await,
            Err(ELSEWHERE)
        );
    }
    let offer = offer_of(&odd.space, bob.id, ada.id, T0);
    assert_eq!(store.put_offer(&offer).await, Err(ELSEWHERE));
    assert_eq!(of_a_move(store, &odd).await, before);

    // From one galaxy to another it goes by an account.
    let ingest = space_in(&analytics, "ingest");
    store.insert_space_in_galaxy(&ingest, ada.id).await.unwrap();
    for to in [analytics.id, finance.id] {
        let answer = store
            .move_space(
                ingest.id,
                1,
                MoveTo::Galaxy(to),
                T0 + 9,
                &move_events(ingest.id),
            )
            .await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
    }
    assert_eq!(read(ingest.id).await, ingest);

    // The Connect name is taken in the galaxy, then by the account.
    let named = |name: &str, owner| Space {
        external: item("Report"),
        owner,
        ..space(name, &ada)
    };
    let theirs = named("theirs", Owner::Galaxy(analytics.id));
    let mine = named("mine", Owner::User(bob.id));
    store.insert_space_in_galaxy(&theirs, ada.id).await.unwrap();
    store.insert_space(&mine).await.unwrap();
    assert_eq!(
        store
            .move_space(mine.id, 1, into, T0 + 9, &move_events(mine.id))
            .await,
        Err(StoreError::ExternalNameTaken)
    );
    assert_eq!(read(mine.id).await.owner, Owner::User(bob.id));
    let offer = offer_of(&theirs, bob.id, ada.id, T0);
    store.put_offer(&offer).await.unwrap();
    assert_eq!(
        store
            .move_space(
                theirs.id,
                1,
                MoveTo::Offered(bob.id),
                T0 + 9,
                &move_events(theirs.id)
            )
            .await,
        Err(StoreError::ExternalNameTaken)
    );
    assert_eq!(read(theirs.id).await.owner, Owner::Galaxy(analytics.id));
    assert_eq!(store.offer(theirs.id).await.unwrap(), Some(offer));
    // Another galaxy has no such name.
    store
        .move_space(
            mine.id,
            1,
            MoveTo::Galaxy(finance.id),
            T0 + 9,
            &move_events(mine.id),
        )
        .await
        .unwrap();
    store
        .move_space(
            theirs.id,
            1,
            MoveTo::Offered(bob.id),
            T0 + 9,
            &move_events(theirs.id),
        )
        .await
        .unwrap();
}

/// A space stays where it is while a deployment of it is under way, in
/// whatever state, and moves once that is over, however it ended.
pub async fn a_deployment_under_way_stops_a_move(store: &HubStore) {
    use crate::model::DeploymentState::{
        Activating, Cancelled, Converting, Failed, Migrating, Planning, Queued, Restoring,
        Starting, Succeeded,
    };
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(ada.id)).await;
    let sales = full(store, &ada, "sales").await;
    let id = sales.space.id;
    let files = store.list_bundles(id).await.unwrap().remove(0);
    let going = [
        Queued, Converting, Planning, Restoring, Migrating, Starting, Activating,
    ];
    let moves = [
        (MoveTo::Galaxy(analytics.id), Succeeded),
        (MoveTo::Offered(bob.id), Failed),
        (MoveTo::Galaxy(analytics.id), Cancelled),
    ];
    for (to, end) in moves {
        let is = store.space(id).await.unwrap().unwrap().revision;
        if to == MoveTo::Offered(bob.id) {
            let offer = offer_of(&sales.space, bob.id, ada.id, T0);
            store.put_offer(&offer).await.unwrap();
        }
        let mut now = deployment(&files, &ada);
        store.lock_space(&now).await.unwrap();
        // The deployment changed nothing of the space's own row.
        assert_eq!(store.space(id).await.unwrap().unwrap().revision, is);
        for state in going {
            let was = std::mem::replace(&mut now.state, state);
            if was != state {
                now = store.update_deployment(&now, was).await.unwrap();
            }
            let before = of_a_move(store, &sales).await;
            assert_eq!(
                store.move_space(id, is, to, T0 + 9, &move_events(id)).await,
                Err(StoreError::InProgress),
                "{to:?} {state:?}"
            );
            assert_eq!(of_a_move(store, &sales).await, before);
        }
        now.state = end;
        now.finished_at = Some(T0 + 8);
        store.update_deployment(&now, Activating).await.unwrap();
        store
            .move_space(id, is, to, T0 + 9, &move_events(id))
            .await
            .unwrap();
    }
}

/// A space stays where it is while a change of it, or a move of its backend,
/// is under way, and moves once that is over. A change that its node left
/// unfinished does not hold the space for good.
pub async fn a_change_or_a_backends_move_under_way_stops_a_move(store: &HubStore) {
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(ada.id)).await;
    let sales = full(store, &ada, "sales").await;
    let id = sales.space.id;
    // Those of another space hold nothing here.
    let other = space("other", &ada);
    store.insert_space(&other).await.unwrap();
    store
        .insert_change(&super::change(&other, &ada, ChangeKind::Restart))
        .await
        .unwrap();
    for (to, late) in [
        (MoveTo::Galaxy(analytics.id), false),
        (MoveTo::Offered(bob.id), false),
        (MoveTo::Galaxy(analytics.id), true),
    ] {
        if to == MoveTo::Offered(bob.id) {
            let offer = offer_of(&sales.space, bob.id, ada.id, T0);
            store.put_offer(&offer).await.unwrap();
        }
        let is = store.space(id).await.unwrap().unwrap().revision;
        let refused = |what: &'static str, at: Millis| {
            let sales = &sales;
            async move {
                let before = of_a_move(store, sales).await;
                assert_eq!(
                    store.move_space(id, is, to, at, &move_events(id)).await,
                    Err(StoreError::InProgress),
                    "{to:?} {what}"
                );
                assert_eq!(of_a_move(store, sales).await, before);
            }
        };

        // A move of the backend, from its first phase until its row ends;
        // the row before its turn holds nothing.
        let mut to_b = super::backends::rebuild(&ada);
        to_b.to_backend = Some("b".to_owned());
        let mut row = super::backends::rebuild_space(&to_b, &sales.space, 0);
        store.insert_rebuild(&to_b, &[row.clone()]).await.unwrap();
        row.state = RebuildSpaceState::Deploying;
        row.phase = Some("stopping".to_owned());
        store.update_rebuild_space(&row, T0 + 1).await.unwrap();
        refused("a phase", T0 + 9).await;
        // The rebuild may be over before the move is.
        store
            .finish_rebuild(to_b.id, RebuildState::Cancelled, T0 + 2)
            .await
            .unwrap();
        refused("a phase of a rebuild that is over", T0 + 9).await;
        row.phase = None;
        row.state = RebuildSpaceState::Failed;
        store.update_rebuild_space(&row, T0 + 3).await.unwrap();

        // A change, in each state it has before its end.
        let mut change = super::change(&sales.space, &ada, ChangeKind::Settings);
        store.insert_change(&change).await.unwrap();
        for state in [ChangeState::Pending, ChangeState::Applying] {
            let was = std::mem::replace(&mut change.state, state);
            if was != state {
                change = store.update_change(&change, was).await.unwrap();
            }
            let until = change.updated_at + CHANGE_RUNS_AT_MOST_MS;
            refused("a change", until - 1).await;
        }
        let mut at = T0 + 9;
        if late {
            at = change.updated_at + CHANGE_RUNS_AT_MOST_MS;
        } else {
            let was = std::mem::replace(&mut change.state, ChangeState::Succeeded);
            change.finished_at = Some(T0 + 8);
            store.update_change(&change, was).await.unwrap();
        }
        store
            .move_space(id, is, to, at, &move_events(id))
            .await
            .unwrap();
    }
}

/// A space with an integration attached as its owner stays where it is: the
/// refusal names each by its name, and nothing changes.
pub async fn an_owner_attachment_stops_a_move_in(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let analytics = galaxy_of(store, "analytics", Principal::User(ada.id)).await;
    let sales = full(store, &ada, "sales").await;
    let id = sales.space.id;
    let into = MoveTo::Galaxy(analytics.id);
    let mut attached = Vec::new();
    for name in ["gitlab", "github"] {
        let service = integration(name);
        store.insert_integration(&service).await.unwrap();
        store
            .put_attachment(
                &attachment_of(&sales.space, &service, AttachedAs::Owner, &ada),
                sales.space.owner,
            )
            .await
            .unwrap();
        attached.push((service.id, name));
    }
    let before = of_a_move(store, &sales).await;
    for names in [&["github", "gitlab"][..], &["github"]] {
        let names = names.iter().map(|name| (*name).to_owned()).collect();
        let is = store.space(id).await.unwrap().unwrap().revision;
        assert_eq!(
            store
                .move_space(id, is, into, T0 + 9, &move_events(id))
                .await,
            Err(StoreError::OwnerAttachments(names))
        );
        if attached.len() == 2 {
            assert_eq!(of_a_move(store, &sales).await, before);
        }
        let (gone, _) = attached.remove(0);
        store
            .delete_attachment(id, gone, sales.space.owner)
            .await
            .unwrap();
    }
    let is = store.space(id).await.unwrap().unwrap().revision;
    store
        .move_space(id, is, into, T0 + 9, &move_events(id))
        .await
        .unwrap();
}

/// What only an account does is not stored for a space of a galaxy: an
/// integration attached as the owner, and the owner's approval (GX-19). A
/// caller who read the space before it moved is told that it changed.
pub async fn a_galaxys_space_has_no_owners_act(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let analytics = galaxy_of(store, "analytics", Principal::User(ada.id)).await;
    let sales = full(store, &ada, "sales").await;
    let id = sales.space.id;
    store
        .move_space(
            id,
            sales.space.revision,
            MoveTo::Galaxy(analytics.id),
            T0 + 9,
            &move_events(id),
        )
        .await
        .unwrap();
    let before = of_a_move(store, &sales).await;
    let approved = Approved {
        by: Some(ada.id),
        ..Approved::default()
    };
    assert_eq!(
        store.set_approved(id, &approved, T0 + 10).await,
        Err(StoreError::Conflict)
    );
    let attached = |way| attachment_of(&sales.space, &sales.integration, way, &ada);
    assert_eq!(
        store
            .put_attachment(&attached(AttachedAs::Owner), Owner::Galaxy(analytics.id))
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(of_a_move(store, &sales).await, before);
    store
        .put_attachment(&attached(AttachedAs::Viewer), Owner::Galaxy(analytics.id))
        .await
        .unwrap();
}

/// Whoever attaches or detaches was allowed it under the owner they read. A
/// space that moved meanwhile, into a galaxy or out of one, keeps what it has,
/// whatever the way of the attachment.
pub async fn an_attachment_is_of_the_owner_that_was_read(store: &HubStore) {
    let (ada, bob) = (user("ada"), user("bob"));
    for u in [&ada, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(ada.id)).await;
    let sales = full(store, &ada, "sales").await;
    let id = sales.space.id;
    let mut service = integration("service");
    service.kind = openseat_types::api::integrations::IntegrationKind::Service;
    store.insert_integration(&service).await.unwrap();
    let (person, team) = (Owner::User(ada.id), Owner::Galaxy(analytics.id));
    let ways = [
        (&sales.integration, AttachedAs::Viewer),
        (&service, AttachedAs::Service),
    ];
    for (read, is, into) in [
        (person, team, MoveTo::Galaxy(analytics.id)),
        (team, Owner::User(bob.id), MoveTo::Offered(bob.id)),
    ] {
        let now = store.space(id).await.unwrap().unwrap();
        if let MoveTo::Offered(to) = into {
            let offer = offer_of(&now, to, ada.id, T0);
            store.put_offer(&offer).await.unwrap();
        }
        store
            .move_space(id, now.revision, into, T0 + 9, &move_events(id))
            .await
            .unwrap();
        assert_eq!(store.space(id).await.unwrap().unwrap().owner, is);
        for (service, way) in ways {
            let new = attachment_of(&sales.space, service, way, &ada);
            store.put_attachment(&new, is).await.unwrap();
            let before = of_a_move(store, &sales).await;
            let mut late = new;
            late.attached_at += 5;
            assert_eq!(
                store.put_attachment(&late, read).await,
                Err(StoreError::Conflict),
                "{way:?}"
            );
            assert_eq!(
                store.delete_attachment(id, service.id, read).await,
                Err(StoreError::Conflict),
                "{way:?}"
            );
            assert_eq!(of_a_move(store, &sales).await, before, "{way:?}");
            assert_eq!(store.delete_attachment(id, service.id, is).await, Ok(true));
        }
    }
}

/// An offer is for one account, once and for seven days.
pub async fn an_offer_ends(store: &HubStore) {
    let (gown, bob, eve) = (user("gown"), user("bob"), user("eve"));
    for u in [&gown, &bob, &eve] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(gown.id)).await;
    let ingest = space_in(&analytics, "ingest");
    store
        .insert_space_in_galaxy(&ingest, gown.id)
        .await
        .unwrap();
    let id = ingest.id;
    let events = move_events(id);
    let accept = |by: UserId, at| store.move_space(id, 1, MoveTo::Offered(by), at, &events);
    assert_eq!(store.offer(id).await.unwrap(), None);
    assert_eq!(store.delete_offer(id, None).await.unwrap(), None);
    assert_eq!(accept(bob.id, T0).await, Err(StoreError::NotFound));

    let first = offer_of(&ingest, bob.id, gown.id, T0);
    assert_eq!(first.expires_at, T0 + 7 * 24 * 60 * 60 * 1000);
    for _ in 0..2 {
        store.put_offer(&first).await.unwrap();
    }
    assert_eq!(store.offer(id).await.unwrap(), Some(first.clone()));
    let last = first.expires_at - 1;
    // Live, for one account.
    for to in [&bob, &eve] {
        let second = offer_of(&ingest, to.id, gown.id, last);
        assert_eq!(store.put_offer(&second).await, Err(StoreError::Conflict));
    }
    assert_eq!(accept(eve.id, T0 + 1).await, Err(StoreError::NotFound));
    let of = |user: &User, now| {
        let id = user.id;
        async move { store.offers_to(id, now).await.unwrap() }
    };
    assert_eq!(of(&bob, last).await, std::slice::from_ref(&first));
    assert_eq!(of(&eve, last).await, []);
    // Past its time: for its account alone, and it is there to be shown.
    for now in [first.expires_at, first.expires_at + 5] {
        assert_eq!(accept(bob.id, now).await, Err(StoreError::Expired));
        assert_eq!(accept(eve.id, now).await, Err(StoreError::NotFound));
        assert_eq!(of(&bob, now).await, []);
    }
    assert_eq!(store.offer(id).await.unwrap(), Some(first.clone()));
    let read = store.space(id).await.unwrap();
    assert_eq!(read, Some(ingest.clone()));
    // Then another takes its place.
    let second = offer_of(&ingest, eve.id, gown.id, first.expires_at);
    store.put_offer(&second).await.unwrap();
    assert_eq!(store.offer(id).await.unwrap(), Some(second.clone()));
    assert_eq!(
        store.delete_offer(id, None).await.unwrap(),
        Some(second.clone())
    );
    assert_eq!(store.offer(id).await.unwrap(), None);
    assert_eq!(
        accept(eve.id, second.created_at).await,
        Err(StoreError::NotFound)
    );

    // Two offers to one account, the oldest first.
    let board = space_in(&analytics, "board");
    store.insert_space_in_galaxy(&board, gown.id).await.unwrap();
    let later = offer_of(&ingest, bob.id, gown.id, T0 + 8);
    let earlier = offer_of(&board, bob.id, gown.id, T0 + 7);
    for offer in [&later, &earlier] {
        store.put_offer(offer).await.unwrap();
    }
    assert_eq!(of(&bob, T0 + 9).await, [earlier.clone(), later.clone()]);
    // The same from the galaxy that made them, and no other's.
    let finance = galaxy_of(store, "finance", Principal::User(eve.id)).await;
    let taxes = space_in(&finance, "taxes");
    store.insert_space_in_galaxy(&taxes, eve.id).await.unwrap();
    let theirs = offer_of(&taxes, bob.id, eve.id, T0);
    store.put_offer(&theirs).await.unwrap();
    let made = |galaxy: &Galaxy, now| {
        let id = galaxy.id;
        async move { store.offers_in(id, now).await.unwrap() }
    };
    let both = [earlier.clone(), later.clone()];
    assert_eq!(made(&analytics, T0 + 9).await, both);
    assert_eq!(made(&finance, T0 + 9).await, [theirs]);
    let past = earlier.expires_at;
    assert_eq!(made(&analytics, past).await, std::slice::from_ref(&later));
    assert_eq!(made(&analytics, later.expires_at).await, []);
    // To nobody, and of nothing.
    store.delete_offer(board.id, None).await.unwrap();
    for wrong in [
        SpaceOffer {
            to_user: UserId::new(),
            ..earlier.clone()
        },
        SpaceOffer {
            space_id: SpaceId::new(),
            ..earlier
        },
    ] {
        assert_eq!(store.put_offer(&wrong).await, Err(StoreError::NotFound));
    }
}

/// An account that is deleted loses the offers to it, and a space that is
/// deleted its offer and its mounts; the volume stays.
pub async fn offers_and_mounts_go_with_their_account_or_space(store: &HubStore) {
    let (gown, bob) = (user("gown"), user("bob"));
    for u in [&gown, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(gown.id)).await;
    let data = testing_galaxies::insert_raw_volume(store, analytics.id, "data", "ready", 40)
        .await
        .unwrap();
    for (n, name) in ["plain", "cascade", "leaving"].into_iter().enumerate() {
        let made = space_in(&analytics, name);
        store.insert_space_in_galaxy(&made, gown.id).await.unwrap();
        testing_galaxies::insert_raw_mount(store, data, made.id, "/data")
            .await
            .unwrap();
        store
            .put_offer(&offer_of(&made, bob.id, gown.id, T0))
            .await
            .unwrap();
        match n {
            0 => {
                // It is refused for a space that anyone has access to.
                let gown = Principal::User(gown.id);
                store.delete_access_rule(made.id, gown).await.unwrap();
                store.delete_space(made.id, 1).await.unwrap();
            }
            1 => store.delete_space_cascade(made.id, 1).await.unwrap(),
            _ => {
                store
                    .delete_space_leaving(made.id, 1, &[], &deleted(&made))
                    .await
                    .unwrap();
            }
        }
        assert_eq!(store.space(made.id).await.unwrap(), None, "{name}");
        assert_eq!(store.offer(made.id).await.unwrap(), None, "{name}");
        let mounts = testing_galaxies::raw_mounts(store, made.id).await.unwrap();
        assert!(mounts.is_empty(), "{name}: {mounts:?}");
    }
    assert_eq!(store.galaxy_counts(analytics.id).await.unwrap().volumes, 1);

    let kept = space_in(&analytics, "kept");
    store.insert_space_in_galaxy(&kept, gown.id).await.unwrap();
    store
        .put_offer(&offer_of(&kept, bob.id, gown.id, T0))
        .await
        .unwrap();
    store.delete_user(bob.id, 1).await.unwrap();
    assert_eq!(store.offer(kept.id).await.unwrap(), None);
    assert_eq!(store.space(kept.id).await.unwrap(), Some(kept));
}

/// The offers an account made end when it is removed from the galaxy, those
/// of this galaxy only, and all of them with the account, each with its
/// event. A withdrawal of the offer that was read leaves a later one.
pub async fn an_offer_ends_with_its_maker(store: &HubStore) {
    let (gown, gadm, bob) = (user("gown"), user("gadm"), user("bob"));
    for u in [&gown, &gadm, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let mut spaces = Vec::new();
    for name in ["analytics", "finance"] {
        let made = galaxy_of(store, name, Principal::User(gown.id)).await;
        give(store, &made, Principal::User(gadm.id), "admin")
            .await
            .unwrap();
        for by in [&gadm, &gown] {
            let space = space_in(&made, &format!("{name}-{}", by.name));
            store.insert_space_in_galaxy(&space, gown.id).await.unwrap();
            let offer = offer_of(&space, bob.id, by.id, T0);
            store.put_offer(&offer).await.unwrap();
            spaces.push((made.clone(), space, offer));
        }
    }
    let ended = async |space: &Space| {
        let events = store.list_events(Some(space.id), None, 50).await.unwrap();
        let of = events.into_iter().filter(|e| e.kind == "space.offer_ended");
        of.map(|e| e.detail).collect::<Vec<_>>()
    };
    let there = async || {
        let mut there = Vec::new();
        for (_, space, _) in &spaces {
            there.push(store.offer(space.id).await.unwrap().is_some());
        }
        there
    };
    assert_eq!(there().await, [true; 4]);

    // Refused, it ends nothing.
    let (analytics, first, offer) = &spaces[0];
    let gadm_too = Principal::User(gadm.id);
    let stale = store.delete_galaxy_member(analytics.id, gadm_too, 99, T0 + 1);
    assert_eq!(stale.await, Err(StoreError::Conflict));
    assert_eq!(there().await, [true; 4]);
    assert!(take(store, analytics, gadm_too).await.unwrap());
    assert_eq!(there().await, [false, true, true, true]);
    let detail = |of: &Galaxy, offer: &SpaceOffer, reason: &str| {
        serde_json::json!({
            "galaxy_id": of.id.to_string(),
            "to_user_id": offer.to_user.to_string(),
            "by_user_id": offer.by_user.to_string(),
            "reason": reason,
        })
    };
    assert_eq!(
        ended(first).await,
        [detail(analytics, offer, "maker_removed")]
    );

    // The account that made one, then the one all were made to.
    store.delete_user(gadm.id, 1).await.unwrap();
    assert_eq!(there().await, [false, true, false, true]);
    let (finance, theirs, offer) = &spaces[2];
    let gone = detail(finance, offer, "account_deleted");
    assert_eq!(ended(theirs).await, [gone]);

    // Another offer took the place of the one that was read.
    let (_, space, read) = &spaces[1];
    let later = offer_of(space, bob.id, gown.id, read.expires_at);
    store.put_offer(&later).await.unwrap();
    let id = space.id;
    assert_eq!(store.delete_offer(id, Some(read)).await.unwrap(), None);
    assert_eq!(store.offer(id).await.unwrap(), Some(later.clone()));
    let taken = store.delete_offer(id, Some(&later)).await.unwrap();
    assert_eq!(taken, Some(later));
    assert_eq!(there().await, [false, false, false, true]);
    store.delete_user(bob.id, 1).await.unwrap();
    assert_eq!(there().await, [false; 4]);
}

/// `max_spaces` counts what was created and what moved in. Lowered below
/// that count it takes no new space, and takes none away.
pub async fn max_spaces_holds(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut analytics = bounded(store, ada.id, 2).await;
    let at = |max| StoreError::AtLimit {
        bound: "max_spaces",
        max,
    };
    let (sales, extra) = (space("sales", &ada), space("extra", &ada));
    for made in [&sales, &extra] {
        store.insert_space(made).await.unwrap();
    }
    let into = MoveTo::Galaxy(analytics.id);
    let ingest = space_in(&analytics, "ingest");
    store.insert_space_in_galaxy(&ingest, ada.id).await.unwrap();
    store
        .move_space(sales.id, 1, into, T0 + 1, &move_events(sales.id))
        .await
        .unwrap();
    let first = analytics.clone();
    let neither = async |max| {
        let refused = space_in(&first, "refused");
        assert_eq!(
            store.insert_space_in_galaxy(&refused, ada.id).await,
            Err(at(max))
        );
        assert_eq!(store.space(refused.id).await.unwrap(), None);
        assert_eq!(
            store
                .move_space(extra.id, 1, into, T0 + 2, &move_events(extra.id))
                .await,
            Err(at(max))
        );
        assert_eq!(store.space(extra.id).await.unwrap(), Some(extra.clone()));
        assert_eq!(store.list_access_rules(extra.id).await.unwrap(), []);
        assert_eq!(store.galaxy_counts(first.id).await.unwrap().spaces, 2);
    };
    neither(2).await;
    analytics.bounds.max_spaces = 1;
    analytics = store.update_galaxy(&analytics).await.unwrap();
    neither(1).await;
    analytics.bounds.max_spaces = 3;
    store.update_galaxy(&analytics).await.unwrap();
    store
        .move_space(extra.id, 1, into, T0 + 2, &move_events(extra.id))
        .await
        .unwrap();
}

/// A write of the access list keeps the rules that are bound, but for the
/// principals whose bound rules it ends and those it names (DL-12).
pub async fn a_bound_rule_is_kept_by_a_write_of_the_access_list(store: &HubStore) {
    let (gown, gpub, bob) = (user("gown"), user("gpub"), user("bob"));
    for u in [&gown, &gpub, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(gown.id)).await;
    let ingest = space_in(&analytics, "ingest");
    store
        .insert_space_in_galaxy(&ingest, gpub.id)
        .await
        .unwrap();
    let bound = bound_rule(&ingest, gpub.id, T0);
    let of = |id| Principal::User(id);
    let plain = rule(&ingest, of(bob.id), SpaceRole::Viewer);
    let rules = || async {
        let mut found = store.list_access_rules(ingest.id).await.unwrap();
        found.sort_by_key(|r| r.principal != of(gpub.id));
        found
    };
    let read = || async { store.space(ingest.id).await.unwrap().unwrap() };

    let mut to = read().await;
    to.visibility = Visibility::AllUsers;
    let stored = store
        .write_access(&to, std::slice::from_ref(&plain), &[])
        .await
        .unwrap();
    assert_eq!(stored, read().await);
    assert_eq!(stored.visibility, Visibility::AllUsers);
    assert_eq!(rules().await, [bound.clone(), plain.clone()]);
    // An unbound rule is dropped by a list without it; ending the bound
    // rule of an account that has none, or an unbound one, does nothing.
    store
        .write_access(&read().await, &[], &[of(gown.id)])
        .await
        .unwrap();
    assert_eq!(rules().await, std::slice::from_ref(&bound));
    store
        .replace_access_rules(ingest.id, std::slice::from_ref(&plain))
        .await
        .unwrap();
    assert_eq!(rules().await, [bound.clone(), plain.clone()]);
    store
        .write_access(
            &read().await,
            std::slice::from_ref(&plain),
            &[of(bob.id), of(gpub.id)],
        )
        .await
        .unwrap();
    assert_eq!(rules().await, std::slice::from_ref(&plain));

    // Named, the rule is the one named, and is not bound: by a list, by a
    // list that ends it too, by the whole list and by itself.
    for way in 0..4 {
        store
            .delete_access_rule(ingest.id, of(gpub.id))
            .await
            .unwrap();
        let first = rule(&ingest, of(gpub.id), SpaceRole::Viewer);
        store.put_access_rule(&first).await.unwrap();
        testing_galaxies::bind_rule(store, ingest.id, of(gpub.id))
            .await
            .unwrap();
        let named = rule(&ingest, of(gpub.id), SpaceRole::Collaborator);
        let list = std::slice::from_ref(&named);
        match way {
            0 => store
                .write_access(&read().await, list, &[])
                .await
                .map(|_| ()),
            1 => {
                let end = [of(gpub.id)];
                store
                    .write_access(&read().await, list, &end)
                    .await
                    .map(|_| ())
            }
            2 => store.replace_access_rules(ingest.id, list).await,
            _ => store.put_access_rule(&named).await,
        }
        .unwrap();
        let now = rules().await;
        assert_eq!(
            (now[0].role, now[0].galaxy_bound),
            (SpaceRole::Collaborator, false),
            "way {way}"
        );
    }
}

/// A consent for a galaxy's space holds for the control revision that the
/// viewer was shown (GX-62).
pub async fn a_grant_for_a_galaxys_space_has_its_control_revision(store: &HubStore) {
    let (gown, vwr) = (user("gown"), user("vwr"));
    for u in [&gown, &vwr] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy_of(store, "analytics", Principal::User(gown.id)).await;
    let finance = galaxy_of(store, "finance", Principal::User(gown.id)).await;
    let board = space_in(&analytics, "board");
    store.insert_space_in_galaxy(&board, gown.id).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    store
        .put_connection(&connection(&vwr, &github))
        .await
        .unwrap();
    store
        .put_attachment(
            &attachment_of(&board, &github, AttachedAs::Viewer, &gown),
            board.owner,
        )
        .await
        .unwrap();
    let shown = control(store, &analytics).await;
    let of = |control_revision, owner| Grant {
        control_revision,
        owner,
        ..grant_of(&vwr, &board, &github)
    };
    let owner = Owner::Galaxy(analytics.id);
    let grant = of(Some(shown), owner);
    store.put_grant(&grant).await.unwrap();
    let read = store.grant(vwr.id, board.id, github.id).await.unwrap();
    assert_eq!(read, Some(grant));

    // Another member: what was shown before is not what holds now.
    give(store, &analytics, Principal::User(vwr.id), "member")
        .await
        .unwrap();
    for (stale, of_owner) in [
        (shown, owner),
        (shown + 2, owner),
        (shown + 1, Owner::Galaxy(finance.id)),
    ] {
        assert_eq!(
            store.put_grant(&of(Some(stale), of_owner)).await,
            Err(StoreError::Conflict)
        );
    }
    for (number, of_owner) in [
        (None, owner),
        (Some(shown + 1), Owner::User(gown.id)),
        (Some(shown + 1), Owner::Unknown),
    ] {
        let answer = store.put_grant(&of(number, of_owner)).await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
    }
    assert_eq!(
        store.put_grant(&of(None, Owner::User(gown.id))).await,
        Err(StoreError::Conflict)
    );
    let again = of(Some(shown + 1), owner);
    store.put_grant(&again).await.unwrap();
    assert_eq!(store.grants_of_user(vwr.id).await.unwrap(), [again]);
}
