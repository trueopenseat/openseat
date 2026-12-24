//! A database of a release that has galaxies, read by this one (piece GX0
//! of the design of galaxies): what it reads, and that it writes nothing of
//! a space whose owner is no account.
//!
//! The cases change the schema by raw SQL, so they take a [`HubStore`] and
//! need the feature `testing`.

use super::integrations::{attachment_of, connection, grant_of, integration};
use super::{T0, alias, bundle, deployment, group, space, user, version};
use crate::HubStore;
use crate::model::{
    AccessRule, Approved, ForeignBundle, Grant, Integration, NEWER_VALUE_NOT_WRITTEN, NotifyWait,
    OWNED_ELSEWHERE, Output, Owner, Principal, SecretChange, Space, SpaceKind, SpaceRole, User,
    Version, note_unknown_owner,
};
use crate::repo::*;
use crate::testing_galaxies::{self, OwnerKindAt, UNKNOWN_KIND};
use crate::testing_roles;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::event::Event;
use openseat_types::id::{EventId, ForeignBundleId, GalaxyId, NodeId, UserId};

const ELSEWHERE: StoreError = StoreError::Invalid(OWNED_ELSEWHERE);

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
        .put_attachment(&attachment_of(&made, &service, AttachedAs::Viewer, owner))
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
    format!(
        "{:#?}",
        (
            store.space(id).await.unwrap(),
            store.list_access_rules(id).await.unwrap(),
            store.list_secrets(id).await.unwrap(),
            store.space_hub(id).await.unwrap(),
            store.attachments(id).await.unwrap(),
            store.grants_of_user(of.owner.id).await.unwrap(),
            store.addresses_of_space(id).await.unwrap(),
            store.source(id).await.unwrap(),
            store.notify(id).await.unwrap(),
            (
                store.mail_settings(id).await.unwrap(),
                store.hooks_of_space(id).await.unwrap(),
                store.list_foreign_bundles().await.unwrap(),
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

/// Every write that refuses a space whose owner is no account, called on
/// `of` as a caller that takes `ada` for its owner would: the store decides
/// by the row. The deletions come last.
async fn every_write(store: &HubStore, of: &Full) -> Vec<(&'static str, Option<StoreError>)> {
    let id = of.space.id;
    let ada = &of.owner;
    // As it was before it was given away, at the revision it has now.
    let fresh = || async {
        let mut now = store.space(id).await.unwrap().unwrap();
        now.owner = Owner::User(ada.id);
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
        store.write_access(&fresh().await, std::slice::from_ref(&to_ada))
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
        store.put_grant(&grant_of(
            ada,
            &Space {
                owner: Owner::User(ada.id),
                ..of.space.clone()
            },
            &of.integration
        ))
    );
    write!(
        "put_attachment",
        store.put_attachment(&attachment_of(
            &of.space,
            &of.integration,
            AttachedAs::Owner,
            ada
        ))
    );
    write!(
        "delete_attachment",
        store.delete_attachment(id, of.integration.id)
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
    store.insert_bundle(&files).await.unwrap();
    write!("insert_version", store.insert_version(&version(&files)));
    write!("lock_space", store.lock_space(&deployment(&files, ada)));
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
    write!("delete_source", store.delete_source(id));
    write!(
        "insert_hook",
        store.insert_hook(
            &super::hooks::run_hook(id, ada, "nightly", &format!("hash-{}", of.space.name)),
            10
        )
    );
    write!(
        "set_schedule_paused",
        store.set_schedule_paused(id, "", true, T0 + 5)
    );
    write!(
        "put_mail_settings",
        store.put_mail_settings(&super::mail::settings(id, ada.id, &["owner"], &[]), 0)
    );
    let mut notify = super::notify::notify_of(&of.space, ada);
    notify.owner = Owner::User(ada.id);
    write!("put_notify", store.put_notify(&notify, 1, NotifyWait::Keep));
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

/// What a newer release stores reads as itself or as unknown, never as a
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

    testing_galaxies::add_newer_schema(store).await.unwrap();
    // Once is enough.
    testing_galaxies::add_newer_schema(store).await.unwrap();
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
        "member",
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

    // The roles are the six of this release.
    assert_eq!(store.list_roles().await.unwrap().len(), 6);
}

/// A space with both owners or with none is `Unknown`, and the list with it
/// still reads. It is said once per space in a process.
pub async fn an_owner_of_both_kinds_or_none_is_unknown(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let service = integration("github");
    store.insert_integration(&service).await.unwrap();
    testing_galaxies::add_newer_schema(store).await.unwrap();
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

/// Without the new columns and tables every owner is an account, no rule is
/// bound, and no galaxy has a name.
pub async fn the_schema_of_today_reads_as_before(store: &HubStore) {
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
    testing_galaxies::add_newer_schema(&second).await.unwrap();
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

/// No write of this release changes a space whose stored owner is no
/// account (DL-4), whatever owner the caller believes in: a galaxy's, or
/// one it does not know. A personal space beside it is written as ever.
pub async fn this_release_writes_no_row_of_a_galaxys_space(store: &HubStore) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let ingest = full(store, &ada, "ingest").await;
    let odd = full(store, &ada, "odd").await;
    let sales = full(store, &ada, "sales").await;
    testing_galaxies::add_newer_schema(store).await.unwrap();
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
    for given in [&ingest, &odd] {
        let before = everything(store, given).await;
        let mut let_through = Vec::new();
        for (name, refused) in every_write(store, given).await {
            if refused != Some(ELSEWHERE) {
                let_through.push((name, refused));
            }
        }
        assert_eq!(let_through, [], "written on {}", given.space.name);
        assert_eq!(everything(store, given).await, before);
    }
    for (name, refused) in every_write(store, &sales).await {
        assert_ne!(refused, Some(ELSEWHERE), "{name} on a personal space");
    }
    // The upgrade that gives spaces a backend leaves them too: they are
    // neither counted nor assigned.
    assert_eq!(store.unassigned().await.unwrap(), 0);
}

/// A value only a newer release writes is refused, not dropped: a rule that
/// lost its bond would give more than was meant (review of A1).
pub async fn a_value_of_a_newer_release_is_refused_and_not_dropped<S: Store>(store: &S) {
    let refused = StoreError::Invalid(NEWER_VALUE_NOT_WRITTEN);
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
        store.write_access(&sales, &both).await,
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
        .put_attachment(&attachment_of(&sales, &github, AttachedAs::Viewer, &ada))
        .await
        .unwrap();
    let plain = grant_of(&ada, &sales, &github);
    let numbered = Grant {
        control_revision: Some(1),
        ..plain.clone()
    };
    assert_eq!(store.put_grant(&numbered).await, Err(refused));
    assert_eq!(store.grants_of_user(ada.id).await.unwrap(), []);
    store.put_grant(&plain).await.unwrap();
}
