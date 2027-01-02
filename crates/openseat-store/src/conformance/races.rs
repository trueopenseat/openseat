//! Races, round after round, over the rules that the SQLite store keeps
//! by having one writer: a second database with writers at once must keep
//! them by its own guards. Each case runs its writers on tasks of their
//! own, let go at the same moment, so that a store with several
//! connections races them for real.

use super::concurrency::{Rounds, at_once};
use super::integrations::{attachment_of, connection, grant_of, integration};
use super::roles::{K2, K4, crowd_key, custom};
use super::runs::{job_plan, output, run};
use super::volumes;
use super::{
    T0, alias, bundle, deployment, device_code, galaxy, galaxy_member, group, member_revision,
    space, user, version,
};
use crate::model::MAX_ROLES_PER_KIND;
use crate::model::{
    DeploymentState, DevicePoll, DeviceStart, DeviceStartLimit, MoveTo, OFFER_LASTS_MS, Owner,
    Principal, SamlCaps, SamlRequest, Source, Space, SpaceKind, SpaceOffer,
    VOLUME_ON_ANOTHER_BACKEND, Volume, VolumeState, VolumeStep,
};
use crate::repo::{Store, StoreError};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::id::GalaxyId;
use openseat_types::permissions::{Perm, RoleKind};
use std::collections::BTreeMap;

const WRITERS: usize = 16;

/// Round after round, many deployments to one space start at once:
/// exactly one is stored and unfinished, the others are told one is in
/// progress.
pub async fn one_deployment_at_a_time_round_after_round<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let files = bundle(&sales, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    for round in Rounds::new() {
        let answers = at_once(WRITERS, |_| {
            let store = store.clone();
            let mine = deployment(&files, &owner);
            async move { (store.lock_space(&mine).await, mine) }
        })
        .await;
        let mut won = Vec::new();
        for (answer, mine) in answers {
            match answer {
                Ok(()) => won.push(mine),
                Err(StoreError::InProgress) => {}
                Err(other) => panic!("round {round}: neither started nor refused: {other}"),
            }
        }
        assert_eq!(won.len(), 1, "round {round}: exactly one deployment starts");
        assert_eq!(store.list_unfinished_deployments().await.unwrap(), won);
        let mut over = won.remove(0);
        over.state = DeploymentState::Failed;
        store
            .update_deployment(&over, DeploymentState::Queued)
            .await
            .unwrap();
    }
}

/// Round after round, many callers poll one approved device code at once:
/// the grant is given exactly once.
pub async fn a_device_grant_is_given_once_round_after_round<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for round in Rounds::new() {
        let device = format!("device-{round}");
        let code = device_code(&device, &format!("user-{round}"));
        store.insert_device_code(&code).await.unwrap();
        store
            .decide_device_code(code.id, ada.id, Some(&["read".to_owned()]), None, T0 + 1)
            .await
            .unwrap()
            .expect("the code is decided");
        let polls = at_once(WRITERS, |_| {
            let store = store.clone();
            let device = device.clone();
            async move { store.poll_device_code(&device, T0 + 2, 0).await.unwrap() }
        })
        .await;
        let mut granted = 0;
        for poll in polls {
            match poll {
                DevicePoll::Granted(row) => {
                    assert_eq!(row.id, code.id);
                    granted += 1;
                }
                DevicePoll::Unknown => {}
                other => panic!("round {round}: unexpected answer: {other:?}"),
            }
        }
        assert_eq!(granted, 1, "round {round}: the grant is given once");
    }
}

/// The network and the prefix of the `n`th of many clients: twelve
/// networks in four prefixes.
fn client(n: usize) -> (String, String) {
    let prefix = n % 4;
    let net = n % 12;
    (
        format!("2001:db8:{prefix}:{net}::/64"),
        format!("2001:db8:{prefix}::/48"),
    )
}

/// Counts by network, by prefix and in all.
fn tally<'a>(clients: impl Iterator<Item = &'a (String, String)>) -> [BTreeMap<&'a str, u64>; 2] {
    let mut by_net = BTreeMap::new();
    let mut by_prefix = BTreeMap::new();
    for (net, prefix) in clients {
        *by_net.entry(net.as_str()).or_insert(0) += 1;
        *by_prefix.entry(prefix.as_str()).or_insert(0) += 1;
    }
    [by_net, by_prefix]
}

/// Round after round, clients of twelve networks in four prefixes start
/// device codes at once. Every limit holds at once: per network, per
/// prefix and in all, with and without making room.
pub async fn device_codes_from_many_networks_stay_within_every_limit<S: Store + Clone + 'static>(
    store: &S,
) {
    for round in Rounds::new() {
        // Each round at its own time, after the codes of the one before
        // expired.
        let now = T0 + round as i64 * 1_000_000;
        let limit = DeviceStartLimit {
            since: now,
            max_from_net: 100,
            max_pending_from_net: 2,
            max_pending_from_prefix: 3,
            max_pending: 5,
            may_evict: round % 2 == 1,
        };
        let answers = at_once(24, |n| {
            let store = store.clone();
            let (net, prefix) = client(n);
            let mut code = device_code(&format!("d-{round}-{n}"), &format!("u-{round}-{n}"));
            code.client_net = net.clone();
            code.client_prefix = prefix.clone();
            code.created_at = now;
            code.updated_at = now;
            code.expires_at = now + 600_000;
            async move {
                let answer = store.start_device_code(&code, now, limit).await.unwrap();
                (code.id, (net, prefix), answer)
            }
        })
        .await;
        let mut pending = Vec::new();
        for (id, at, answer) in &answers {
            match answer {
                DeviceStart::Stored { evicted } => {
                    assert!(limit.may_evict || *evicted == 0, "round {round}");
                }
                DeviceStart::TooManyFromNet => {}
                DeviceStart::Busy => assert!(!limit.may_evict, "round {round}: busy"),
            }
            if !matches!(answer, DeviceStart::Stored { .. }) {
                continue;
            }
            let stored = store.device_code(*id).await.unwrap();
            if stored.is_some_and(|c| c.expires_at > now) {
                pending.push(at.clone());
            }
        }
        let [by_net, by_prefix] = tally(pending.iter());
        assert!(
            by_net.values().all(|n| *n <= 2),
            "round {round}: a network has more than its share pending: {by_net:?}"
        );
        assert!(
            by_prefix.values().all(|n| *n <= 3),
            "round {round}: a prefix has more than its share pending: {by_prefix:?}"
        );
        assert_eq!(
            pending.len(),
            5,
            "round {round}: the codes pending in all are the limit"
        );
    }
}

/// Round after round, clients of twelve networks in four prefixes start
/// SAML sign-ins at once. Every cap on waiting sign-ins holds at once.
pub async fn saml_sign_ins_from_many_networks_stay_within_every_cap<S: Store + Clone + 'static>(
    store: &S,
) {
    let caps = SamlCaps {
        per_net: 2,
        per_prefix: 3,
        total: 5,
    };
    for round in Rounds::new() {
        let now = T0 + round as i64 * 1_000_000;
        let keys = at_once(24, |n| {
            let store = store.clone();
            let (net, prefix) = client(n);
            let request = SamlRequest {
                key: format!("key-{round}-{n}"),
                provider_id: "corp".to_owned(),
                nonce_hash: format!("nonce-{round}-{n}"),
                request_id: format!("_req-{round}-{n}"),
                tracker: vec![1],
                return_to: "/".to_owned(),
                fresh: false,
                reauth_device: None,
                reauth_user: None,
                client_net: net.clone(),
                client_prefix: prefix.clone(),
                created_at: now,
                expires_at: now + 600_000,
            };
            async move {
                store.insert_saml_request(&request, caps).await.unwrap();
                (request.key, (net, prefix))
            }
        })
        .await;
        let mut waiting = Vec::new();
        for (key, at) in &keys {
            if store.saml_request(key).await.unwrap().is_some() {
                waiting.push(at.clone());
            }
        }
        let [by_net, by_prefix] = tally(waiting.iter());
        assert!(
            by_net.values().all(|n| *n <= 2),
            "round {round}: a network has more than its share waiting: {by_net:?}"
        );
        assert!(
            by_prefix.values().all(|n| *n <= 3),
            "round {round}: a prefix has more than its share waiting: {by_prefix:?}"
        );
        // Each start makes room for itself, and the room it makes is
        // never more than one: the oldest of its network is of its prefix
        // too, so after that eviction neither the prefix nor the total is
        // at its cap. So the total climbs to the cap and stays there.
        assert_eq!(
            waiting.len(),
            5,
            "round {round}: the sign-ins waiting in all are the cap"
        );
    }
}

/// A job space with a version, as the races of activation need.
async fn job_space<S: Store>(store: &S) -> (crate::model::User, crate::model::Space) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut report = space("report", &ada);
    report.kind = SpaceKind::Job;
    report.content_type = "quarto".to_owned();
    store.insert_space(&report).await.unwrap();
    (ada, report)
}

/// Round after round, a version is made active while the space's settings
/// change, both from the same revision. Exactly one wins. An activation
/// that lost changed nothing: no active version, no setting, no refresh
/// run.
pub async fn an_activation_and_a_change_of_settings_at_once<S: Store + Clone + 'static>(store: &S) {
    let (ada, report) = job_space(store).await;
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    for round in Rounds::new() {
        let at = T0 + 1 + round as i64;
        let current = store.space(report.id).await.unwrap().unwrap();
        let mut made = version(&files);
        made.plan = job_plan();
        let made = store.insert_version(&made).await.unwrap();
        let mut activated = current.clone();
        activated.active_version_id = Some(made.id);
        activated.updated_at = at;
        activated.settings.job.schedule = Some(format!("{} 7 * * *", round % 60));
        let mut refresh = run(&made, &ada);
        refresh.trigger = RunTrigger::Refresh;
        refresh.requested_by = None;
        refresh.created_at = at;
        refresh.updated_at = at;
        let mut changed = current.clone();
        changed.title = Some(format!("round {round}"));
        changed.updated_at = at;
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (activated, changed, refresh) =
                (activated.clone(), changed.clone(), refresh.clone());
            async move {
                if n == 0 {
                    store
                        .activate_job_version_with(&activated, None, std::slice::from_ref(&refresh))
                        .await
                        .map(|done| done.space)
                } else {
                    store.update_space(&changed).await
                }
            }
        })
        .await;
        let stored = store.space(report.id).await.unwrap().unwrap();
        match (&answers[0], &answers[1]) {
            (Ok(space), Err(StoreError::Conflict)) => {
                assert_eq!(&stored, space, "round {round}");
                assert_eq!(stored.active_version_id, Some(made.id));
                assert!(store.run(refresh.id).await.unwrap().is_some());
            }
            (Err(StoreError::Conflict), Ok(space)) => {
                assert_eq!(&stored, space, "round {round}");
                assert_eq!(stored.active_version_id, current.active_version_id);
                assert_eq!(stored.settings, current.settings);
                assert_eq!(
                    store.run(refresh.id).await.unwrap(),
                    None,
                    "round {round}: a lost activation stored its refresh run"
                );
            }
            other => panic!("round {round}: not exactly one winner: {other:?}"),
        }
    }
}

/// Round after round, output is published while it is deleted. The space
/// never serves an output that is gone.
pub async fn a_space_never_serves_an_output_that_is_gone<S: Store + Clone + 'static>(store: &S) {
    let (ada, report) = job_space(store).await;
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut first = version(&files);
    first.plan = job_plan();
    let first = store.insert_version(&first).await.unwrap();
    let mut active = store.space(report.id).await.unwrap().unwrap();
    active.active_version_id = Some(first.id);
    store.activate_job_version(&active, None).await.unwrap();
    for round in Rounds::new() {
        let at = T0 + 1 + round as i64;
        let current = store.space(report.id).await.unwrap().unwrap();
        let serving = current.active_version_id.expect("an active version");
        let serving = store.version(serving).await.unwrap().unwrap();

        // An output of the active version, published and deleted at once.
        let mut ended = run(&serving, &ada);
        ended.created_at = at;
        store.insert_run(&ended).await.unwrap();
        ended.state = RunState::Succeeded;
        ended.started_at = Some(at);
        ended.finished_at = Some(at);
        let ended = store.update_run(&ended, RunState::Queued).await.unwrap();
        let made = output(&ended);
        store.insert_output(&made).await.unwrap();
        let answers = at_once(2, |n| {
            let store = store.clone();
            let id = made.id;
            async move {
                if n == 0 {
                    store.publish_output(id, at).await
                } else {
                    store.delete_output(id).await.map(|()| true)
                }
            }
        })
        .await;
        match (&answers[0], &answers[1]) {
            (Ok(true), Err(StoreError::InUse))
            | (Ok(false) | Err(StoreError::NotFound), Ok(true)) => {}
            other => panic!("round {round}: published and deleted: {other:?}"),
        }
        if let Some(now) = store.current_output(report.id, "").await.unwrap() {
            assert!(
                store.output(now.id).await.unwrap().is_some(),
                "round {round}: the space serves an output that is gone"
            );
        }
    }
}

/// Round after round, a version is made active while it is deleted. The
/// space never points at a version that is gone.
pub async fn an_active_version_is_never_deleted<S: Store + Clone + 'static>(store: &S) {
    let (_, report) = job_space(store).await;
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut first = version(&files);
    first.plan = job_plan();
    let first = store.insert_version(&first).await.unwrap();
    let mut active = store.space(report.id).await.unwrap().unwrap();
    active.active_version_id = Some(first.id);
    store.activate_job_version(&active, None).await.unwrap();
    for round in Rounds::new() {
        let at = T0 + 1 + round as i64;
        let mut next = version(&files);
        next.plan = job_plan();
        let next = store.insert_version(&next).await.unwrap();
        let mut activated = store.space(report.id).await.unwrap().unwrap();
        activated.active_version_id = Some(next.id);
        activated.updated_at = at;
        let answers = at_once(2, |n| {
            let store = store.clone();
            let activated = activated.clone();
            async move {
                if n == 0 {
                    store
                        .activate_job_version(&activated, None)
                        .await
                        .map(|_| ())
                } else {
                    store.delete_version(next.id, at).await
                }
            }
        })
        .await;
        match (&answers[0], &answers[1]) {
            (Ok(()), Err(StoreError::InUse)) | (Err(StoreError::NotFound), Ok(())) => {}
            other => panic!("round {round}: made active and deleted: {other:?}"),
        }
        let stored = store.space(report.id).await.unwrap().unwrap();
        let pointed = stored.active_version_id.expect("an active version");
        assert!(
            store.version(pointed).await.unwrap().is_some(),
            "round {round}: the space's active version is gone"
        );
    }
}

/// Round after round, a variant that left seven days ago is purged while
/// an activation brings it back. Either what was kept is the variant's
/// again or it is gone, never both, and the variant never points at an
/// output that is gone.
pub async fn a_purge_and_a_variant_coming_back_at_once<S: Store + Clone + 'static>(store: &S) {
    use crate::model::VARIANT_KEPT_MS;
    use openseat_types::params::{ParamDecls, VariantName};
    use openseat_types::settings::VariantSettings;
    let (ada, report) = job_space(store).await;
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut declared = version(&files);
    declared.plan = job_plan();
    declared.params = serde_json::from_value::<ParamDecls>(serde_json::json!({
        "region": { "type": "string", "default": "EMEA" }
    }))
    .unwrap();
    let declared = store.insert_version(&declared).await.unwrap();
    let apac = VariantName::parse("apac").unwrap();
    let apac_settings = VariantSettings {
        params: [("region".to_owned(), serde_json::json!("APAC"))].into(),
        ..VariantSettings::default()
    };
    let with_apac = |mut space: crate::model::Space, at: i64| {
        space.active_version_id = Some(declared.id);
        space
            .settings
            .variants
            .insert(apac.clone(), apac_settings.clone());
        space.updated_at = at;
        space
    };
    for round in Rounds::new() {
        let base = T0 + round as i64 * 3 * VARIANT_KEPT_MS;
        // `apac` is in the settings and has output of its own.
        let current = store.space(report.id).await.unwrap().unwrap();
        store
            .activate_job_version_with(&with_apac(current, base + 1), None, &[])
            .await
            .unwrap();
        let mut ran = run(&declared, &ada);
        ran.variant = "apac".to_owned();
        ran.params = serde_json::json!({ "region": "APAC" }).as_object().cloned();
        ran.created_at = base + 1;
        store.insert_run(&ran).await.unwrap();
        ran.state = RunState::Succeeded;
        ran.started_at = Some(base + 1);
        ran.finished_at = Some(base + 1);
        let ran = store.update_run(&ran, RunState::Queued).await.unwrap();
        let made = output(&ran);
        store.insert_output(&made).await.unwrap();
        assert!(store.publish_output(made.id, base + 1).await.unwrap());
        // It leaves.
        let mut without = store.space(report.id).await.unwrap().unwrap();
        without.settings.variants.clear();
        without.updated_at = base + 2;
        let left = store
            .activate_job_version_with(&without, None, &[])
            .await
            .unwrap();
        assert_eq!(left.gone, ["apac"], "round {round}");

        // Seven days later: purged and brought back at once.
        let due = base + 2 + VARIANT_KEPT_MS;
        let back = with_apac(left.space.clone(), due);
        let answers = at_once(2, |n| {
            let store = store.clone();
            let back = back.clone();
            async move {
                if n == 0 {
                    store
                        .purge_gone_variants(due)
                        .await
                        .map(|purged| (purged.iter().any(|p| p.variant == "apac"), false))
                } else {
                    store
                        .activate_job_version_with(&back, None, &[])
                        .await
                        .map(|done| (false, done.returned.iter().any(|v| v == "apac")))
                }
            }
        })
        .await;
        let purged = answers[0]
            .as_ref()
            .unwrap_or_else(|e| panic!("round {round}: the purge failed: {e}"))
            .0;
        let returned = match &answers[1] {
            Ok((_, returned)) => *returned,
            Err(StoreError::Conflict) => {
                // The purge changed the space first: bring it back now.
                let current = store.space(report.id).await.unwrap().unwrap();
                let done = store
                    .activate_job_version_with(&with_apac(current, due), None, &[])
                    .await
                    .unwrap();
                done.returned.iter().any(|v| v == "apac")
            }
            Err(other) => panic!("round {round}: the activation failed: {other}"),
        };
        assert!(
            !(purged && returned),
            "round {round}: the variant was purged and came back with what was kept"
        );
        assert!(
            store.gone_variants(report.id).await.unwrap().is_empty(),
            "round {round}: a record of the variant is left"
        );
        let now = store.current_output(report.id, "apac").await.unwrap();
        if let Some(now) = &now {
            assert!(
                store.output(now.id).await.unwrap().is_some(),
                "round {round}: the variant serves an output that is gone"
            );
        }
        if returned {
            assert_eq!(now.as_ref().map(|o| o.id), Some(made.id), "round {round}");
        }
        if purged {
            assert_eq!(now, None, "round {round}");
        }
    }
}

/// Round after round, a space is made to follow its source while an
/// integration is attached to it as `owner`. Never both.
pub async fn following_and_an_owner_attachment_at_once<S: Store + Clone + 'static>(store: &S) {
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    for round in Rounds::new() {
        let team = space(&format!("team-{round}"), &bob);
        store.insert_space(&team).await.unwrap();
        let source = Source {
            space_id: team.id,
            created_at: T0,
            updated_at: T0,
            revision: 1,
            integration_id: github.id,
            repository: "acme/analytics".to_owned(),
            git_ref: "main".to_owned(),
            path: ".".to_owned(),
            set_by: bob.id,
            set_at: T0,
            follow: true,
            tried_commit: None,
            tries: 0,
            tried_given_up: false,
            stopped_reason: None,
            poll_requested_at: None,
            early_polled_at: None,
        };
        let owner = attachment_of(&team, &github, AttachedAs::Owner, &bob);
        let answers = at_once(8, |n| {
            let store = store.clone();
            let (source, owner, owned) = (source.clone(), owner.clone(), team.owner);
            async move {
                if n % 2 == 0 {
                    (true, store.put_source(&source).await.map(|_| ()))
                } else {
                    (false, store.put_attachment(&owner, owned).await)
                }
            }
        })
        .await;
        let mut followed = false;
        let mut attached = false;
        for (is_source, answer) in answers {
            match answer {
                Ok(()) if is_source => followed = true,
                Ok(()) => attached = true,
                Err(StoreError::Conflict) => {}
                Err(other) => panic!("round {round}: neither stored nor refused: {other}"),
            }
        }
        assert!(
            followed != attached,
            "round {round}: followed {followed}, attached as owner {attached}"
        );
        let follows = store
            .source(team.id)
            .await
            .unwrap()
            .is_some_and(|s| s.follow);
        let as_owner = store
            .attachment(team.id, github.id)
            .await
            .unwrap()
            .is_some_and(|a| a.attached_as == AttachedAs::Owner);
        assert!(
            !(follows && as_owner),
            "round {round}: the space follows and has an owner attachment"
        );
    }
}

/// Round after round, viewers' consent is stored while the integration is
/// detached, or the viewer's connection removed. No grant is left.
pub async fn a_grant_and_a_detach_or_a_disconnect_at_once<S: Store + Clone + 'static>(store: &S) {
    let bob = user("bob");
    let ada = user("ada");
    for u in [&bob, &ada] {
        store.insert_user(u).await.unwrap();
    }
    let team = space("team", &bob);
    store.insert_space(&team).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let viewer = attachment_of(&team, &github, AttachedAs::Viewer, &bob);
    for round in Rounds::new() {
        store.put_attachment(&viewer, team.owner).await.unwrap();
        if store.connection(ada.id, github.id).await.unwrap().is_none() {
            store
                .put_connection(&connection(&ada, &github))
                .await
                .unwrap();
        }
        let detach = round % 2 == 0;
        let answers = at_once(8, |n| {
            let store = store.clone();
            let grant = grant_of(&ada, &team, &github);
            let (space, integration, user) = (team.id, github.id, ada.id);
            let owned = team.owner;
            async move {
                if n > 0 {
                    store.put_grant(&grant).await
                } else if detach {
                    store
                        .delete_attachment(space, integration, owned)
                        .await
                        .map(|_| ())
                } else {
                    store.delete_connection(user, integration).await.map(|_| ())
                }
            }
        })
        .await;
        for answer in &answers[1..] {
            assert!(
                matches!(answer, Ok(()) | Err(StoreError::Conflict)),
                "round {round}: {answer:?}"
            );
        }
        answers[0]
            .as_ref()
            .unwrap_or_else(|e| panic!("round {round}: the removal failed: {e}"));
        assert_eq!(
            store.grant(ada.id, team.id, github.id).await.unwrap(),
            None,
            "round {round}: a grant outlived its {}",
            if detach { "attachment" } else { "connection" }
        );
    }
}

// The races below run within the shorter time of `Rounds::short`.

/// Two answers of a race in which one writer must win: the removal, and
/// an insert that refers to what it removes, which may be refused.
fn refused_for_a_parent<T: std::fmt::Debug>(
    round: usize,
    what: &str,
    answer: &Result<T, StoreError>,
) {
    assert!(
        matches!(
            answer,
            Ok(_) | Err(StoreError::InUse | StoreError::NotFound)
        ),
        "round {round}: {what}: {answer:?}"
    );
}

/// Round after round, an account is deleted while a token is made for it,
/// and a group while a member is added to it. The delete always succeeds,
/// and nothing that refers to the account or the group is left.
pub async fn a_delete_and_an_insert_that_refers_to_it<S: Store + Clone + 'static>(store: &S) {
    use super::{group, token};
    let member = user("member");
    store.insert_user(&member).await.unwrap();
    for round in Rounds::short() {
        if round % 2 == 0 {
            let gone = user(&format!("gone-{round}"));
            store.insert_user(&gone).await.unwrap();
            let revision = store.user(gone.id).await.unwrap().unwrap().revision;
            let made = token(&gone, &format!("token-{round}"));
            let answers = at_once(2, |n| {
                let store = store.clone();
                let made = made.clone();
                async move {
                    if n == 0 {
                        store.delete_user(gone.id, revision).await.map(|_| ())
                    } else {
                        store.insert_token(&made).await
                    }
                }
            })
            .await;
            answers[0]
                .as_ref()
                .unwrap_or_else(|e| panic!("round {round}: the account is not deleted: {e}"));
            refused_for_a_parent(round, "the token", &answers[1]);
            assert_eq!(store.user(gone.id).await.unwrap(), None, "round {round}");
            assert_eq!(
                store.token(made.id).await.unwrap(),
                None,
                "round {round}: a token outlived its account"
            );
        } else {
            let gone = group(&format!("gone-{round}"));
            store.insert_group(&gone).await.unwrap();
            let revision = store.group(gone.id).await.unwrap().unwrap().revision;
            let answers = at_once(2, |n| {
                let store = store.clone();
                async move {
                    if n == 0 {
                        store.delete_group(gone.id, revision).await.map(|_| ())
                    } else {
                        store.add_group_member(gone.id, member.id, T0).await
                    }
                }
            })
            .await;
            answers[0]
                .as_ref()
                .unwrap_or_else(|e| panic!("round {round}: the group is not deleted: {e}"));
            refused_for_a_parent(round, "the member", &answers[1]);
            assert_eq!(store.group(gone.id).await.unwrap(), None, "round {round}");
            assert!(
                !store
                    .list_groups_of_user(member.id)
                    .await
                    .unwrap()
                    .iter()
                    .any(|g| g.id == gone.id),
                "round {round}: a membership outlived its group"
            );
        }
    }
}

/// The `n`th of four pairs of eight, which do not meet, turned by `round`.
fn pair<T: Copy>(all: &[T], n: usize, round: usize) -> Vec<T> {
    let at = (n * 2 + round) % 8;
    vec![all[at], all[(at + 1) % 8]]
}

/// Round after round, the members of one group are replaced by several
/// writers at once, and the groups of one user from one source by several
/// sign-ins at once. What is stored is exactly what one of them wrote.
pub async fn replacements_of_members_at_once<S: Store + Clone + 'static>(store: &S) {
    use super::group;
    use openseat_types::id::{GroupId, UserId};
    use std::collections::BTreeSet;
    let mut people = Vec::new();
    for n in 0..8 {
        let u = user(&format!("person-{n}"));
        store.insert_user(&u).await.unwrap();
        people.push(u.id);
    }
    let team = group("team");
    store.insert_group(&team).await.unwrap();
    let mut from_corp = Vec::new();
    for n in 0..8 {
        let mut g = group(&format!("corp-{n}"));
        g.source = "corp".to_owned();
        store.insert_group(&g).await.unwrap();
        from_corp.push(g.id);
    }
    let signed_in = people[0];
    let by = crate::model::Identity {
        id: crate::model::IdentityId::new(),
        created_at: T0,
        user_id: signed_in,
        provider: "corp".to_owned(),
        subject: "person-0".to_owned(),
    };
    store.insert_identity(&by).await.unwrap();
    for round in Rounds::short() {
        // Writer `n` writes the pair it is given; the pairs do not meet.
        let members: Vec<Vec<UserId>> = (0..4).map(|n| pair(&people, n, round)).collect();
        let groups: Vec<Vec<GroupId>> = (0..4).map(|n| pair(&from_corp, n, round)).collect();
        let answers = at_once(8, |n| {
            let store = store.clone();
            let (members, groups) = (members.clone(), groups.clone());
            async move {
                if n < 4 {
                    store.set_group_members(team.id, &members[n], T0).await
                } else {
                    store
                        .set_groups_of_user_from(signed_in, "corp", by.id, &groups[n - 4], T0)
                        .await
                }
            }
        })
        .await;
        for answer in &answers {
            assert_eq!(answer, &Ok(()), "round {round}");
        }
        let stored: BTreeSet<UserId> = store
            .list_group_members(team.id)
            .await
            .unwrap()
            .iter()
            .map(|u| u.id)
            .collect();
        assert!(
            members
                .iter()
                .any(|m| m.iter().copied().collect::<BTreeSet<_>>() == stored),
            "round {round}: the members are no one writer's: {stored:?}"
        );
        let stored: BTreeSet<GroupId> = store
            .list_groups_of_user(signed_in)
            .await
            .unwrap()
            .iter()
            .filter(|g| g.source == "corp")
            .map(|g| g.id)
            .collect();
        assert!(
            groups
                .iter()
                .any(|g| g.iter().copied().collect::<BTreeSet<_>>() == stored),
            "round {round}: the groups are no one sign-in's: {stored:?}"
        );
    }
}

/// Round after round, an alias is removed while a content session is
/// made at it, and a user signs out while a content session is made from
/// the session. The removal always succeeds, and no content session is
/// left at an address or of a session that is gone.
pub async fn a_removal_and_a_content_session_at_once<S: Store + Clone + 'static>(store: &S) {
    use super::{alias, session};
    use crate::model::{ContentSession, ContentSessionId, SessionAddress};
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    for round in Rounds::short() {
        let from = session(&ada, &format!("session-{round}"));
        store.insert_session(&from).await.unwrap();
        let by_alias = round % 2 == 0;
        let at = alias(&sales, &format!("alias-{round}"));
        if by_alias {
            store.insert_address(&at, 1000).await.unwrap();
        }
        let made = ContentSession {
            id: ContentSessionId::new(),
            created_at: T0,
            updated_at: T0,
            revision: 1,
            session_id: from.id,
            at: by_alias.then_some(SessionAddress {
                space_id: sales.id,
                address_id: at.id,
            }),
            value_hash: format!("content-{round}"),
            expires_at: T0 + 1000,
        };
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (made, value) = (made.clone(), at.value.clone());
            async move {
                if n == 1 {
                    store.insert_content_session(&made).await
                } else if by_alias {
                    match store.delete_address(sales.id, &value, T0).await {
                        Ok(Some(_)) => Ok(()),
                        Ok(None) => panic!("round {round}: the alias is not found"),
                        Err(e) => Err(e),
                    }
                } else {
                    store
                        .delete_sessions_of_user(ada.id, None)
                        .await
                        .map(|_| ())
                }
            }
        })
        .await;
        answers[0]
            .as_ref()
            .unwrap_or_else(|e| panic!("round {round}: the removal failed: {e}"));
        refused_for_a_parent(round, "the content session", &answers[1]);
        assert_eq!(
            store.content_session(made.id).await.unwrap(),
            None,
            "round {round}: a content session outlived its {}",
            if by_alias { "address" } else { "session" }
        );
    }
}

/// Round after round, a space's old runs are pruned while a retry of the
/// oldest is stored. The pruning always succeeds, and a retry stored
/// refers to no run that is gone.
pub async fn a_pruning_and_a_retry_at_once<S: Store + Clone + 'static>(store: &S) {
    let (ada, report) = job_space(store).await;
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut made = version(&files);
    made.plan = job_plan();
    let made = store.insert_version(&made).await.unwrap();
    for round in Rounds::short() {
        let at = T0 + 1 + round as i64;
        let mut finished = Vec::new();
        for _ in 0..2 {
            let mut ran = run(&made, &ada);
            ran.created_at = at;
            store.insert_run(&ran).await.unwrap();
            ran.state = RunState::Failed;
            ran.started_at = Some(at);
            ran.finished_at = Some(at);
            finished.push(store.update_run(&ran, RunState::Queued).await.unwrap());
        }
        let mut retry = run(&made, &ada);
        retry.retry_of = Some(finished[0].id);
        retry.attempt = 2;
        retry.created_at = at;
        let answers = at_once(2, |n| {
            let store = store.clone();
            let retry = retry.clone();
            async move {
                if n == 0 {
                    store.prune_runs(report.id, 1, at).await.map(|_| ())
                } else {
                    store.insert_run(&retry).await
                }
            }
        })
        .await;
        answers[0]
            .as_ref()
            .unwrap_or_else(|e| panic!("round {round}: the pruning failed: {e}"));
        refused_for_a_parent(round, "the retry", &answers[1]);
        if let Some(stored) = store.run(retry.id).await.unwrap()
            && let Some(of) = stored.retry_of
        {
            assert!(
                store.run(of).await.unwrap().is_some(),
                "round {round}: a retry refers to a run that is gone"
            );
        }
        // The next round starts from no queued retry.
        if answers[1].is_ok() {
            let mut over = store.run(retry.id).await.unwrap().unwrap();
            over.state = RunState::Failed;
            over.finished_at = Some(at);
            store.update_run(&over, RunState::Queued).await.unwrap();
        }
    }
}

/// Round after round, a space is deleted while a deployment to it starts.
/// The delete always succeeds, and no deployment is left of a space that
/// is gone.
pub async fn a_delete_and_a_deployment_at_once<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    for round in Rounds::short() {
        let gone = space(&format!("gone-{round}"), &owner);
        store.insert_space(&gone).await.unwrap();
        let files = bundle(&gone, "sha256:aaaa");
        store.insert_bundle(&files).await.unwrap();
        let revision = store.space(gone.id).await.unwrap().unwrap().revision;
        let started = deployment(&files, &owner);
        let answers = at_once(2, |n| {
            let store = store.clone();
            let started = started.clone();
            async move {
                if n == 0 {
                    store.delete_space_cascade(gone.id, revision).await
                } else {
                    store.lock_space(&started).await
                }
            }
        })
        .await;
        answers[0]
            .as_ref()
            .unwrap_or_else(|e| panic!("round {round}: the space is not deleted: {e}"));
        refused_for_a_parent(round, "the deployment", &answers[1]);
        assert_eq!(store.space(gone.id).await.unwrap(), None, "round {round}");
        assert_eq!(
            store.deployment(started.id).await.unwrap(),
            None,
            "round {round}: a deployment outlived its space"
        );
    }
}

/// Round after round, several writers store a space's mail settings from
/// the same revision. Exactly one wins, and its settings are stored.
pub async fn mail_settings_written_at_once<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let mut read = 0;
    for round in Rounds::short() {
        let answers = at_once(4, |n| {
            let store = store.clone();
            let mine = super::mail::settings(
                sales.id,
                ada.id,
                &[&format!("w{n}-{round}@example.com")],
                &["owner"],
            );
            async move { store.put_mail_settings(&mine, read).await }
        })
        .await;
        let mut won = Vec::new();
        for answer in answers {
            match answer {
                Ok(Some(row)) => won.push(row),
                Err(StoreError::Conflict) => {}
                other => panic!("round {round}: neither stored nor refused: {other:?}"),
            }
        }
        assert_eq!(won.len(), 1, "round {round}: exactly one writer wins");
        assert_eq!(
            store.mail_settings(sales.id).await.unwrap().as_ref(),
            Some(&won[0]),
            "round {round}"
        );
        read = won[0].revision;
    }
}

/// Round after round, output of the active version is published while
/// another version is made active. The space never serves output of a
/// version that is not its active one.
pub async fn an_activation_and_a_publication_at_once<S: Store + Clone + 'static>(store: &S) {
    let (ada, report) = job_space(store).await;
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut first = version(&files);
    first.plan = job_plan();
    let first = store.insert_version(&first).await.unwrap();
    let mut active = store.space(report.id).await.unwrap().unwrap();
    active.active_version_id = Some(first.id);
    store.activate_job_version(&active, None).await.unwrap();
    for round in Rounds::short() {
        let at = T0 + 1 + round as i64;
        let current = store.space(report.id).await.unwrap().unwrap();
        let serving = current.active_version_id.expect("an active version");
        let serving = store.version(serving).await.unwrap().unwrap();
        let mut ended = run(&serving, &ada);
        ended.created_at = at;
        store.insert_run(&ended).await.unwrap();
        ended.state = RunState::Succeeded;
        ended.started_at = Some(at);
        ended.finished_at = Some(at);
        let ended = store.update_run(&ended, RunState::Queued).await.unwrap();
        let made = output(&ended);
        store.insert_output(&made).await.unwrap();
        let mut next = version(&files);
        next.plan = job_plan();
        let next = store.insert_version(&next).await.unwrap();
        let mut activated = current.clone();
        activated.active_version_id = Some(next.id);
        activated.updated_at = at;
        let answers = at_once(2, |n| {
            let store = store.clone();
            let activated = activated.clone();
            async move {
                if n == 0 {
                    store.publish_output(made.id, at).await.map(|_| ())
                } else {
                    store
                        .activate_job_version(&activated, None)
                        .await
                        .map(|_| ())
                }
            }
        })
        .await;
        answers[0]
            .as_ref()
            .unwrap_or_else(|e| panic!("round {round}: the publication failed: {e}"));
        assert!(
            matches!(answers[1], Ok(()) | Err(StoreError::Conflict)),
            "round {round}: {:?}",
            answers[1]
        );
        let stored = store.space(report.id).await.unwrap().unwrap();
        if let Some(now) = store.current_output(report.id, "").await.unwrap() {
            assert_eq!(
                Some(now.version_id),
                stored.active_version_id,
                "round {round}: the space serves output of a version that is not active"
            );
        }
    }
}

/// Round after round, several rebuilds are started at once. Exactly one
/// is stored, and it is the one running.
pub async fn one_rebuild_of_many_started_at_once<S: Store + Clone + 'static>(store: &S) {
    use super::backends::{rebuild, rebuild_space};
    use openseat_types::api::rebuilds::RebuildState;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    for round in Rounds::short() {
        let rows: Vec<_> = (0..8).map(|_| rebuild(&ada)).collect();
        let answers = at_once(8, |n| {
            let store = store.clone();
            let row = rows[n].clone();
            let spaces = vec![rebuild_space(&row, &sales, 0)];
            async move { store.insert_rebuild(&row, &spaces).await }
        })
        .await;
        let started: Vec<_> = rows
            .iter()
            .zip(&answers)
            .filter_map(|(row, answer)| match answer {
                Ok(true) => Some(row.id),
                Ok(false) => None,
                Err(e) => panic!("round {round}: neither stored nor refused: {e}"),
            })
            .collect();
        assert_eq!(started.len(), 1, "round {round}: exactly one rebuild runs");
        let (running, _) = store.running_rebuild().await.unwrap().unwrap();
        assert_eq!(running.id, started[0], "round {round}");
        for row in &rows {
            if row.id != started[0] {
                assert_eq!(store.rebuild(row.id).await.unwrap(), None, "round {round}");
            }
        }
        store
            .finish_rebuild(started[0], RebuildState::Finished, T0 + 1)
            .await
            .unwrap();
    }
}

/// Round after round, several callers record a space's backend at once,
/// each its own name, and several record the configured backends at
/// once, each with a kind of its own for one name. One name, and one
/// kind, is recorded; every caller is told which.
pub async fn backends_recorded_at_once<S: Store + Clone + 'static>(store: &S) {
    use crate::model::KindClash;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for round in Rounds::short() {
        let fresh = space(&format!("fresh-{round}"), &ada);
        store.insert_space(&fresh).await.unwrap();
        let recorded = at_once(4, |n| {
            let store = store.clone();
            async move {
                store
                    .record_space_backend(fresh.id, &format!("b{n}"))
                    .await
                    .unwrap()
            }
        })
        .await;
        assert!(
            recorded.iter().all(|r| r == &recorded[0]),
            "round {round}: callers were told of different backends: {recorded:?}"
        );
        assert_eq!(
            store.space_backend(fresh.id).await.unwrap().as_ref(),
            Some(&recorded[0]),
            "round {round}"
        );

        let name = format!("r{round}");
        let kind = |n: usize| {
            if n.is_multiple_of(2) {
                "local"
            } else {
                "testing"
            }
        };
        let clashes = at_once(4, |n| {
            let store = store.clone();
            let configured = vec![(name.clone(), kind(n).to_owned())];
            async move { store.sync_backends(&configured, T0).await.unwrap() }
        })
        .await;
        let rows: Vec<_> = store
            .backends()
            .await
            .unwrap()
            .into_iter()
            .filter(|b| b.name == name)
            .collect();
        assert_eq!(rows.len(), 1, "round {round}: one row for the name");
        for (n, clash) in clashes.iter().enumerate() {
            let expected = if kind(n) == rows[0].kind {
                vec![]
            } else {
                vec![KindClash {
                    name: name.clone(),
                    recorded: rows[0].kind.clone(),
                    configured: kind(n).to_owned(),
                }]
            };
            assert_eq!(clash, &expected, "round {round}: caller {n}");
        }
    }
}

/// [5.2d1] Round after round, many members ask for a run of one space
/// that skips, and then all try to take the runs that wait. Exactly one
/// request is admitted in a round; the others are told which run is
/// active. With room for two, never more than two runs are `running`,
/// and each run is taken by one member only (C84).
pub async fn the_gate_of_a_space_s_runs_holds_among_many<S: Store + Clone + 'static>(store: &S) {
    use crate::model::{Admitted, NodeId, RunGate, TakeGate, Taken};
    use openseat_types::settings::Concurrency;
    let (ada, report) = job_space(store).await;
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut made = version(&files);
    made.plan = job_plan();
    let made = store.insert_version(&made).await.unwrap();
    for round in Rounds::short() {
        let at = T0 + 1 + round as i64;
        // Requests at once, the space skipping: one run.
        let skip = RunGate {
            concurrency: Concurrency::Skip,
            queue: 100,
        };
        let asked: Vec<_> = (0..WRITERS).map(|_| run(&made, &ada)).collect();
        let answers = at_once(WRITERS, |n| {
            let store = store.clone();
            let wanted = asked[n].clone();
            async move { store.request_run(&wanted, skip).await }
        })
        .await;
        let admitted: Vec<usize> = (0..WRITERS)
            .filter(|n| answers[*n] == Ok(Admitted::Yes))
            .collect();
        assert_eq!(admitted.len(), 1, "round {round}: {answers:?}");
        let first = asked[admitted[0]].clone();
        for (n, answer) in answers.iter().enumerate() {
            if n != admitted[0] {
                assert_eq!(
                    answer,
                    &Ok(Admitted::AlreadyActive(first.id, RunState::Queued)),
                    "round {round}"
                );
            }
        }
        // Three more wait beside it; every member tries to take every
        // one of the four, with room for two.
        let allow = RunGate {
            concurrency: Concurrency::Allow,
            queue: 100,
        };
        let mut waiting = vec![first];
        for _ in 0..3 {
            let next = run(&made, &ada);
            assert_eq!(store.request_run(&next, allow).await, Ok(Admitted::Yes));
            waiting.push(next);
        }
        let room = TakeGate {
            one: false,
            per_space: Some(2),
            concurrency: Concurrency::Allow,
        };
        let takes = at_once(WRITERS, |n| {
            let store = store.clone();
            let waiting = waiting.clone();
            async move {
                let node = NodeId(format!("node-{n}"));
                let mut took = Vec::new();
                // Each member starts at another run.
                for k in 0..waiting.len() {
                    let mut next = waiting[(n + k) % waiting.len()].clone();
                    next.state = RunState::Running;
                    next.updated_at = at;
                    next.started_at = Some(at);
                    match store.take_run(&next, &node, room, false).await? {
                        Taken::Yes(stored) => {
                            assert_eq!(stored.node_id, node.0);
                            took.push(stored.id);
                        }
                        Taken::NoRoom | Taken::NotQueued => {}
                        Taken::HeldBy(other) => panic!("held by {other:?}"),
                    }
                }
                Ok::<_, StoreError>(took)
            }
        })
        .await;
        let mut took: Vec<_> = takes
            .into_iter()
            .flat_map(|answer| answer.unwrap_or_else(|e| panic!("round {round}: {e}")))
            .collect();
        took.sort();
        let going: Vec<_> = store
            .list_unfinished_runs_of(report.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.state == RunState::Running)
            .collect();
        assert_eq!(going.len(), 2, "round {round}: two fit, and two are taken");
        let mut ids: Vec<_> = going.iter().map(|row| row.id).collect();
        ids.sort();
        assert_eq!(took, ids, "round {round}: each run was taken by one member");
        // The next round starts from no unfinished run.
        for row in store.list_unfinished_runs_of(report.id).await.unwrap() {
            let mut over = row.clone();
            over.state = RunState::Cancelled;
            over.finished_at = Some(at);
            store.update_run(&over, row.state).await.unwrap();
        }
    }
}

/// Round after round, two roles are made at once when 63 of the kind
/// exist: one is stored and the other is refused, and the kind never holds
/// more than 64.
pub async fn two_roles_made_at_once_at_the_limit_leave_sixty_four<S: Store + Clone + 'static>(
    store: &S,
) {
    // Three space roles are seeded.
    for n in 0..MAX_ROLES_PER_KIND - 4 {
        let key = crowd_key(n);
        store
            .insert_role(&custom(
                RoleKind::Space,
                &key,
                &format!("crowd-{n}"),
                &[Perm::SpaceOpen],
            ))
            .await
            .unwrap();
    }
    let space_roles = |roles: Vec<crate::model::RoleRow>| {
        roles.iter().filter(|r| r.kind == RoleKind::Space).count()
    };
    for round in 0..20 {
        assert_eq!(
            space_roles(store.list_roles().await.unwrap()),
            MAX_ROLES_PER_KIND - 1,
            "round {round}"
        );
        let answers = at_once(2, |n| {
            let store = store.clone();
            let key = crowd_key(1000 + 2 * round + n);
            async move {
                let made = custom(
                    RoleKind::Space,
                    &key,
                    &format!("race-{key}"),
                    &[Perm::SpaceOpen],
                );
                (key, store.insert_role(&made).await)
            }
        })
        .await;
        let stored: Vec<&String> = answers
            .iter()
            .filter(|(_, answer)| answer.is_ok())
            .map(|(key, _)| key)
            .collect();
        assert_eq!(stored.len(), 1, "round {round}: {answers:?}");
        for (_, answer) in &answers {
            assert!(
                matches!(answer, Ok(_) | Err(StoreError::TooMany)),
                "round {round}: {answer:?}"
            );
        }
        assert_eq!(
            space_roles(store.list_roles().await.unwrap()),
            MAX_ROLES_PER_KIND,
            "round {round}"
        );
        // Back to 63 for the next round.
        let won = store
            .role(RoleKind::Space, stored[0])
            .await
            .unwrap()
            .unwrap();
        store
            .delete_role(RoleKind::Space, &won.key, won.revision, None, T0)
            .await
            .unwrap();
    }
}

/// Round after round, a server role is deleted while a group is given it:
/// no group is left that names a role that is gone.
pub async fn a_role_deleted_while_a_group_is_given_it_leaves_no_group_naming_it<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    let support = group("support");
    store.insert_group(&support).await.unwrap();
    for round in 0..20 {
        // The role exists and nothing holds it.
        let role = match store.role(RoleKind::Server, K4).await.unwrap() {
            Some(role) => role,
            None => {
                store
                    .insert_role(&custom(RoleKind::Server, K4, "reviewer", &[]))
                    .await
                    .unwrap();
                store.role(RoleKind::Server, K4).await.unwrap().unwrap()
            }
        };
        let current = store.group(support.id).await.unwrap().unwrap();
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (id, revision) = (support.id, current.revision);
            let key_revision = role.revision;
            async move {
                if n == 0 {
                    store
                        .delete_role(RoleKind::Server, K4, key_revision, None, T0)
                        .await
                        .map(|_| ())
                } else {
                    store
                        .set_group_server_role(id, revision, Some((K4, key_revision)), T0)
                        .await
                        .map(|_| ())
                }
            }
        })
        .await;
        let after = store.role(RoleKind::Server, K4).await.unwrap();
        let held = store.group_server_roles().await.unwrap();
        match (&after, held.as_slice()) {
            (Some(_), [(id, key)]) => assert_eq!((*id, key.as_str()), (support.id, K4)),
            (None, []) => {}
            other => panic!("round {round}: {other:?} after {answers:?}"),
        }
        // Whichever won, the loser was refused.
        assert!(
            answers
                .iter()
                .all(|a| matches!(a, Ok(()) | Err(StoreError::InUse | StoreError::NotFound))),
            "round {round}: {answers:?}"
        );
        // Let go of the role for the next round.
        if after.is_some() {
            let g = store.group(support.id).await.unwrap().unwrap();
            store
                .set_group_server_role(support.id, g.revision, None, T0)
                .await
                .unwrap();
        }
    }
}

/// Round after round, a role is deleted while it is given to an account, to
/// a new account, to a rule and to a set of rules: afterwards the role
/// exists and what was given names it, or it is gone and no row names its
/// key. No write fails with anything but `NotFound` or `InUse`.
pub async fn a_role_deleted_while_it_is_given_leaves_nothing_naming_it<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    use crate::model::{AccessRule, Principal, ServerRole, SpaceRole};
    let (k4, k2) = (
        ServerRole::parse(K4).unwrap(),
        SpaceRole::parse(K2).unwrap(),
    );
    let mgr = user("mgr");
    store.insert_user(&mgr).await.unwrap();
    let sales = space("sales", &mgr);
    store.insert_space(&sales).await.unwrap();
    let rule = |role| AccessRule {
        created_at: T0,
        space_id: sales.id,
        principal: Principal::User(mgr.id),
        role,
        galaxy_bound: false,
    };
    for act in 0..4 {
        for round in 0..5 {
            // Both roles exist and nothing holds them.
            for (kind, key) in [(RoleKind::Server, K4), (RoleKind::Space, K2)] {
                if store.role(kind, key).await.unwrap().is_none() {
                    store
                        .insert_role(&custom(kind, key, &format!("role-{round}-{act}"), &[]))
                        .await
                        .unwrap();
                }
            }
            let (kind, key) = if act == 0 || act == 1 {
                (RoleKind::Server, K4)
            } else {
                (RoleKind::Space, K2)
            };
            let revision = store.role(kind, key).await.unwrap().unwrap().revision;
            let current = store.user(mgr.id).await.unwrap().unwrap();
            let fresh_user = user(&format!("new-{act}-{round}"));
            let answers = at_once(2, |n| {
                let store = store.clone();
                let (current, fresh_user, mgr_rule) =
                    (current.clone(), fresh_user.clone(), rule(k2));
                let sales_id = sales.id;
                async move {
                    if n == 0 {
                        return store
                            .delete_role(kind, key, revision, None, T0)
                            .await
                            .map(|_| ());
                    }
                    match act {
                        0 => {
                            let mut changed = current;
                            changed.role = k4;
                            store.update_user(&changed).await.map(|_| ())
                        }
                        1 => {
                            let mut made = fresh_user;
                            made.role = k4;
                            store.insert_user(&made).await
                        }
                        2 => store.put_access_rule(&mgr_rule).await,
                        _ => store.replace_access_rules(sales_id, &[mgr_rule]).await,
                    }
                }
            })
            .await;
            assert!(
                answers
                    .iter()
                    .all(|a| matches!(a, Ok(()) | Err(StoreError::InUse | StoreError::NotFound))),
                "act {act} round {round}: {answers:?}"
            );
            let role_is_there = store.role(kind, key).await.unwrap().is_some();
            let used = store.role_use(kind, key).await.unwrap();
            if !role_is_there {
                assert_eq!(
                    (used.users, used.groups, used.rules),
                    (0, 0, 0),
                    "act {act} round {round}: rows name a role that is gone: {answers:?}"
                );
            }
            // Let go of the role for the next round.
            let mut back = store.user(mgr.id).await.unwrap().unwrap();
            if back.role != ServerRole::Publisher {
                back.role = ServerRole::Publisher;
                store.update_user(&back).await.unwrap();
            }
            store
                .replace_access_rules(sales.id, &[rule(SpaceRole::Viewer)])
                .await
                .unwrap();
            if let Some(made) = store.user_by_name(&fresh_user.name).await.unwrap() {
                let mut back = made;
                back.role = ServerRole::Publisher;
                store.update_user(&back).await.unwrap();
            }
        }
    }
}

/// Round after round, a role is deleted while a token that names it is
/// made: afterwards the role is gone and no token names it. The insert was
/// refused, or its token is among the revoked.
pub async fn a_role_deleted_while_a_token_naming_it_is_made_leaves_no_such_token<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    use super::token;
    let owner = user("pub-owner");
    store.insert_user(&owner).await.unwrap();
    for round in 0..50 {
        let key = crowd_key(round);
        let role = custom(RoleKind::Space, &key, "log-reader", &[Perm::SpaceOpen]);
        store.insert_role(&role).await.unwrap();
        let revision = store
            .role(RoleKind::Space, &key)
            .await
            .unwrap()
            .unwrap()
            .revision;
        let mut made = token(&owner, &format!("hash-{round}"));
        made.scopes = vec![format!("space-role:{key}:sales")];
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (key, made) = (key.clone(), made.clone());
            async move {
                if n == 0 {
                    store
                        .delete_role(RoleKind::Space, &key, revision, None, T0)
                        .await
                        .map(Some)
                } else {
                    store.insert_token(&made).await.map(|()| None)
                }
            }
        })
        .await;
        let deleted = match &answers[0] {
            Ok(Some(deleted)) => deleted,
            other => panic!("round {round}: the role is not deleted: {other:?}"),
        };
        match &answers[1] {
            Ok(_) => assert_eq!(
                deleted.revoked,
                std::slice::from_ref(&made),
                "round {round}: the token was written and not revoked"
            ),
            Err(StoreError::NotFound) => assert_eq!(deleted.revoked, [], "round {round}"),
            Err(e) => panic!("round {round}: the token: {e}"),
        }
        assert_eq!(
            store.role(RoleKind::Space, &key).await.unwrap(),
            None,
            "round {round}"
        );
        assert_eq!(
            store.token(made.id).await.unwrap(),
            None,
            "round {round}: a token names a role that is gone"
        );
    }
}

/// Fifty times, two owners of a galaxy remove each other at once: one of
/// them is told that it is the last, and one owner is left.
pub async fn two_owners_who_remove_each_other_leave_one<S: Store + Clone + 'static>(store: &S) {
    let (one, two) = (user("gown"), user("gown2"));
    store.insert_user(&one).await.unwrap();
    store.insert_user(&two).await.unwrap();
    let both = [Principal::User(one.id), Principal::User(two.id)];
    let analytics = galaxy("analytics");
    let first = galaxy_member(&analytics, both[0], "owner");
    store.insert_galaxy(&analytics, &first, 9).await.unwrap();
    for round in 0..50 {
        let mut read = [0, 0];
        for (principal, read) in both.into_iter().zip(&mut read) {
            let owner = galaxy_member(&analytics, principal, "owner");
            let is = member_revision(store, analytics.id, principal).await;
            let stored = store.put_galaxy_member(&owner, is, 1).await.unwrap();
            *read = stored.revision;
        }
        let answers = at_once(2, |n| {
            let store = store.clone();
            let mut demoted = galaxy_member(&analytics, both[n], "member");
            demoted.updated_at = T0 + 1;
            async move {
                // Half of the rounds take the role, half the whole row.
                if round % 2 == 0 {
                    let gone = store.delete_galaxy_member(demoted.galaxy_id, both[n], read[n], T0);
                    gone.await.map(|_| ())
                } else {
                    store
                        .put_galaxy_member(&demoted, read[n], 1)
                        .await
                        .map(|_| ())
                }
            }
        })
        .await;
        let done = answers.iter().filter(|a| a.is_ok()).count();
        let last = Err(StoreError::LastOwner);
        assert!(
            done == 1 && answers.contains(&last),
            "round {round}: {answers:?}"
        );
        let members = store.galaxy_members(analytics.id).await.unwrap();
        let owners = members.iter().filter(|m| m.direct_owner).count();
        assert_eq!(owners, 1, "round {round}: {members:?}");
    }
}

/// Fifty times, a galaxy is made while a space (or an alias) takes a name
/// that begins with the galaxy's and `--`: exactly one of the two is stored
/// (GX-77).
pub async fn a_galaxy_and_a_space_that_take_one_prefix_do_not_both_win<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    let gown = user("gown");
    store.insert_user(&gown).await.unwrap();
    let sales = space("sales", &gown);
    store.insert_space(&sales).await.unwrap();
    for round in 0..50 {
        let team = galaxy(&format!("team{round}"));
        let owner = galaxy_member(&team, Principal::User(gown.id), "owner");
        let label = format!("team{round}--x");
        let (made, other) = (space(&label, &gown), alias(&sales, &label));
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (team, owner) = (team.clone(), owner.clone());
            let (made, other) = (made.clone(), other.clone());
            async move {
                if n == 0 {
                    store.insert_galaxy(&team, &owner, 100).await
                } else if round % 2 == 0 {
                    store.insert_space(&made).await
                } else {
                    store.insert_address(&other, 100).await.map(|_| ())
                }
            }
        })
        .await;
        let lost = Err(StoreError::AddressTaken);
        let is_there = (
            store.galaxy(team.id).await.unwrap().is_some(),
            store.address_by_value(&label).await.unwrap().is_some(),
        );
        assert_eq!(
            (is_there.0, is_there.1),
            (answers[0].is_ok(), answers[1].is_ok()),
            "round {round}: {answers:?}"
        );
        assert!(
            is_there.0 != is_there.1 && answers.contains(&lost),
            "round {round}: {answers:?}"
        );
    }
}

/// Fifty times, a galaxy role is deleted while it is given to a member: the
/// role is there and the member has it, or it is gone and no member's row
/// names it.
pub async fn a_member_is_not_given_a_role_that_is_being_deleted<S: Store + Clone + 'static>(
    store: &S,
) {
    let (gown, gmem) = (user("gown"), user("gmem"));
    store.insert_user(&gown).await.unwrap();
    store.insert_user(&gmem).await.unwrap();
    let analytics = galaxy("analytics");
    let owner = galaxy_member(&analytics, Principal::User(gown.id), "owner");
    store.insert_galaxy(&analytics, &owner, 9).await.unwrap();
    for round in 0..50 {
        let key = crowd_key(round);
        let role = custom(RoleKind::Galaxy, &key, "steward", &[Perm::GalaxyOpen]);
        let revision = store.insert_role(&role).await.unwrap().revision;
        let given = galaxy_member(&analytics, Principal::User(gmem.id), &key);
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (key, given) = (key.clone(), given.clone());
            async move {
                if n == 0 {
                    let gone = store.delete_role(RoleKind::Galaxy, &key, revision, None, T0);
                    gone.await.map(|_| ())
                } else {
                    store
                        .put_galaxy_member(&given, 0, revision)
                        .await
                        .map(|_| ())
                }
            }
        })
        .await;
        let role_is_there = store.role(RoleKind::Galaxy, &key).await.unwrap().is_some();
        let members = store.galaxy_members(analytics.id).await.unwrap();
        let held = members.iter().any(|m| m.role == key);
        assert_eq!(held, role_is_there, "round {round}: {answers:?}");
        let want = if held {
            [Err(StoreError::InUse), Ok(())]
        } else {
            [Ok(()), Err(StoreError::NotFound)]
        };
        assert_eq!(answers, want, "round {round}");
        // Let go of the role for the next round.
        let is = member_revision(store, analytics.id, given.principal).await;
        store
            .delete_galaxy_member(analytics.id, given.principal, is, T0)
            .await
            .unwrap();
        store
            .delete_role(RoleKind::Galaxy, &key, revision, None, T0)
            .await
            .unwrap();
    }
}

/// Fifty times, an account (or a group) is deleted while it is made a member
/// of a galaxy: it is deleted, and it holds no role of the galaxy.
pub async fn a_member_and_the_delete_of_its_account_leave_no_row<S: Store + Clone + 'static>(
    store: &S,
) {
    let gown = user("gown");
    store.insert_user(&gown).await.unwrap();
    let analytics = galaxy("analytics");
    let owner = galaxy_member(&analytics, Principal::User(gown.id), "owner");
    store.insert_galaxy(&analytics, &owner, 9).await.unwrap();
    for round in 0..50 {
        let (gmem, team) = (user("gmem"), group("team"));
        store.insert_user(&gmem).await.unwrap();
        store.insert_group(&team).await.unwrap();
        let principal = if round % 2 == 0 {
            Principal::User(gmem.id)
        } else {
            Principal::Group(team.id)
        };
        let given = galaxy_member(&analytics, principal, "publisher");
        let before = control_revision(store, analytics.id).await;
        let answers = at_once(2, |n| {
            let store = store.clone();
            let given = given.clone();
            async move {
                match (n, given.principal) {
                    (0, Principal::User(id)) => store.delete_user(id, 1).await.map(|_| ()),
                    (0, Principal::Group(id)) => store.delete_group(id, 1).await.map(|_| ()),
                    _ => store.put_galaxy_member(&given, 0, 1).await.map(|_| ()),
                }
            }
        })
        .await;
        assert_eq!(answers[0], Ok(()), "round {round}");
        assert!(
            matches!(answers[1], Ok(()) | Err(StoreError::NotFound)),
            "round {round}: {answers:?}"
        );
        // The row that was made is gone again: both moved the revision. A
        // row left behind would be read as nobody, and moved it once.
        let moved = control_revision(store, analytics.id).await - before;
        let want = if answers[1].is_ok() { 2 } else { 0 };
        assert_eq!(moved, want, "round {round}: {answers:?}");
        assert_eq!(store.galaxy_members(analytics.id).await.unwrap().len(), 1);
        if round % 2 == 0 {
            store.delete_group(team.id, 1).await.unwrap();
        } else {
            store.delete_user(gmem.id, 1).await.unwrap();
        }
    }
}

async fn control_revision<S: Store>(store: &S, id: GalaxyId) -> i64 {
    store.galaxy(id).await.unwrap().unwrap().control_revision
}

/// Fifty times, two people make one member at once, and then change it at
/// once, each at the revision both read: one of them is told that it
/// changed, and what the other wrote is stored.
pub async fn two_writes_of_one_member_do_not_overwrite_each_other<S: Store + Clone + 'static>(
    store: &S,
) {
    let gown = user("gown");
    store.insert_user(&gown).await.unwrap();
    let analytics = galaxy("analytics");
    let owner = galaxy_member(&analytics, Principal::User(gown.id), "owner");
    store.insert_galaxy(&analytics, &owner, 9).await.unwrap();
    for round in 0..50 {
        let team = group(&format!("team-{round}"));
        store.insert_group(&team).await.unwrap();
        let principal = Principal::Group(team.id);
        for roles in [["member", "publisher"], ["admin", "owner"]] {
            let read = member_revision(store, analytics.id, principal).await;
            let answers = at_once(2, |n| {
                let store = store.clone();
                let wanted = galaxy_member(&analytics, principal, roles[n]);
                async move { store.put_galaxy_member(&wanted, read, 1).await }
            })
            .await;
            let won: Vec<_> = answers.iter().filter_map(|a| a.as_ref().ok()).collect();
            assert!(
                won.len() == 1 && answers.contains(&Err(StoreError::Conflict)),
                "round {round}: {answers:?}"
            );
            let members = store.galaxy_members(analytics.id).await.unwrap();
            assert!(members.contains(won[0]), "round {round}: {members:?}");
        }
        store.delete_group(team.id, 1).await.unwrap();
    }
}

/// A hundred times, one of two owners of a galaxy leaves while the account
/// of the other is disabled: the one who leaves is told that it is the last,
/// or the galaxy has no owner and whoever disabled the account sees that in
/// the next read.
pub async fn an_owner_who_leaves_while_the_other_is_disabled_is_noticed<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    let (one, mut two) = (user("gown"), user("gown2"));
    store.insert_user(&one).await.unwrap();
    store.insert_user(&two).await.unwrap();
    let analytics = galaxy("analytics");
    let ownerless = [(analytics.id, analytics.name.clone())];
    let first = galaxy_member(&analytics, Principal::User(one.id), "owner");
    let second = galaxy_member(&analytics, Principal::User(two.id), "owner");
    store.insert_galaxy(&analytics, &first, 9).await.unwrap();
    store.put_galaxy_member(&second, 0, 1).await.unwrap();
    for round in 0..100 {
        let read = member_revision(store, analytics.id, first.principal).await;
        let answers = at_once(2, |n| {
            let store = store.clone();
            let mut demoted = first.clone();
            demoted.role = "member".to_owned();
            let mut disabled = two.clone();
            disabled.disabled = true;
            async move {
                // Some reads first move the disabling along the other write.
                for _ in 0..n * (round / 4 % 4) {
                    store.user(disabled.id).await.unwrap();
                }
                match (n, round % 2) {
                    (0, 0) => {
                        let gone = store.delete_galaxy_member(
                            demoted.galaxy_id,
                            demoted.principal,
                            read,
                            T0,
                        );
                        return (gone.await.map(|_| ()), Vec::new());
                    }
                    (0, _) => {
                        let done = store.put_galaxy_member(&demoted, read, 1).await;
                        return (done.map(|_| ()), Vec::new());
                    }
                    // Two rounds of the four with each of the two methods.
                    _ if round % 4 < 2 => store.update_user(&disabled).await.unwrap(),
                    _ => store.update_user_keeping_an_admin(&disabled).await.unwrap(),
                };
                (Ok(()), store.ownerless_galaxies().await.unwrap())
            }
        })
        .await;
        let left = &answers[0].0;
        if left.is_ok() {
            assert_eq!(answers[1].1, ownerless, "round {round}: nobody is told");
        } else {
            assert_eq!(left, &Err(StoreError::LastOwner), "round {round}");
        }
        // Both own it again.
        two = store.user(two.id).await.unwrap().unwrap();
        two.disabled = false;
        two = store.update_user(&two).await.unwrap();
        let read = member_revision(store, analytics.id, first.principal).await;
        store.put_galaxy_member(&first, read, 1).await.unwrap();
    }
}

/// Fifty times, one of two owners of a galaxy leaves while the account of
/// the other is deleted: the one who leaves is told that it is the last, or
/// the answer of the delete names the galaxy.
pub async fn an_owner_who_leaves_while_the_other_is_deleted_is_noticed<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    let one = user("gown");
    store.insert_user(&one).await.unwrap();
    let analytics = galaxy("analytics");
    let first = galaxy_member(&analytics, Principal::User(one.id), "owner");
    store.insert_galaxy(&analytics, &first, 9).await.unwrap();
    for round in 0..50 {
        let two = user("gown2");
        store.insert_user(&two).await.unwrap();
        let second = galaxy_member(&analytics, Principal::User(two.id), "owner");
        store.put_galaxy_member(&second, 0, 1).await.unwrap();
        let read = member_revision(store, analytics.id, first.principal).await;
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (galaxy, principal) = (analytics.id, first.principal);
            async move {
                if n == 0 {
                    let gone = store.delete_galaxy_member(galaxy, principal, read, T0);
                    gone.await.map(|_| Vec::new())
                } else {
                    store.delete_user(two.id, 1).await
                }
            }
        })
        .await;
        let want = if answers[0].is_ok() {
            vec![(analytics.id, analytics.name.clone())]
        } else {
            assert_eq!(answers[0], Err(StoreError::LastOwner), "round {round}");
            Vec::new()
        };
        assert_eq!(answers[1], Ok(want.clone()), "round {round}");
        assert_eq!(store.ownerless_galaxies().await.unwrap(), want);
        let read = member_revision(store, analytics.id, first.principal).await;
        store.put_galaxy_member(&first, read, 1).await.unwrap();
    }
}

/// Fifty times, a galaxy is made while the account of its first owner is
/// deleted: it is not made, or the answer of the delete names it.
pub async fn a_galaxy_and_the_delete_of_its_owner_are_in_one_order<S: Store + Clone + 'static>(
    store: &S,
) {
    for round in 0..50 {
        let gown = user("gown");
        store.insert_user(&gown).await.unwrap();
        let analytics = galaxy("analytics");
        let owner = galaxy_member(&analytics, Principal::User(gown.id), "owner");
        let answers = at_once(2, |n| {
            let store = store.clone();
            let (analytics, owner) = (analytics.clone(), owner.clone());
            async move {
                if n == 0 {
                    let made = store.insert_galaxy(&analytics, &owner, 9).await;
                    made.map(|()| Vec::new())
                } else {
                    store.delete_user(gown.id, 1).await
                }
            }
        })
        .await;
        let made = store.galaxy(analytics.id).await.unwrap();
        assert_eq!(made.is_some(), answers[0].is_ok(), "round {round}");
        let want = if let Some(made) = made {
            store.delete_galaxy(made.id, made.revision).await.unwrap();
            vec![(analytics.id, analytics.name.clone())]
        } else {
            assert_eq!(answers[0], Err(StoreError::NotFound), "round {round}");
            Vec::new()
        };
        assert_eq!(answers[1], Ok(want), "round {round}");
    }
}

/// Twenty writers at once take a space each into a galaxy with room for
/// three, half of them by making it there and half by moving it in: three
/// are in it, round after round.
pub async fn a_galaxy_is_not_filled_past_its_bound<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for round in 0..10 {
        let mut analytics = galaxy(&format!("analytics{round}"));
        analytics.bounds.max_spaces = 3;
        let owner = galaxy_member(&analytics, Principal::User(ada.id), "owner");
        store.insert_galaxy(&analytics, &owner, 99).await.unwrap();
        let mut spaces = Vec::new();
        for n in 0..20 {
            let mut made = space(&format!("s{round}-{n}"), &ada);
            if n % 2 == 0 {
                store.insert_space(&made).await.unwrap();
            } else {
                made.owner = Owner::Galaxy(analytics.id);
            }
            spaces.push(made);
        }
        let answers = at_once(20, |n| {
            let (store, made, id) = (store.clone(), spaces[n].clone(), analytics.id);
            async move {
                if n % 2 == 0 {
                    let events = super::move_events(made.id);
                    let moved = store.move_space(made.id, 1, MoveTo::Galaxy(id), T0, &events);
                    moved.await.map(|_| ())
                } else {
                    store.insert_space_in_galaxy(&made, ada.id).await
                }
            }
        })
        .await;
        let full = StoreError::AtLimit {
            bound: "max_spaces",
            max: 3,
        };
        let refused: Vec<_> = answers.into_iter().filter_map(Result::err).collect();
        assert_eq!(refused, vec![full; 17], "round {round}");
        let counts = store.galaxy_counts(analytics.id).await.unwrap();
        assert_eq!(counts.spaces, 3, "round {round}");
    }
}

/// Fifty times, a galaxy is deleted while a space is made in it and another
/// moves into it: either the galaxy is there with what is in it, or none of
/// them is in it.
pub async fn a_galaxy_is_not_deleted_under_a_new_space<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for round in 0..50 {
        let analytics = galaxy(&format!("analytics{round}"));
        let owner = galaxy_member(&analytics, Principal::User(ada.id), "owner");
        store.insert_galaxy(&analytics, &owner, 99).await.unwrap();
        let sales = space(&format!("sales{round}"), &ada);
        store.insert_space(&sales).await.unwrap();
        let ingest = Space {
            owner: Owner::Galaxy(analytics.id),
            ..space(&format!("ingest{round}"), &ada)
        };
        let answers = at_once(3, |n| {
            let store = store.clone();
            let (sales, ingest, id) = (sales.id, ingest.clone(), analytics.id);
            async move {
                match n {
                    0 => store.delete_galaxy(id, 1).await,
                    1 => store.insert_space_in_galaxy(&ingest, ada.id).await,
                    _ => {
                        let events = super::move_events(sales);
                        let moved = store.move_space(sales, 1, MoveTo::Galaxy(id), T0, &events);
                        moved.await.map(|_| ())
                    }
                }
            }
        })
        .await;
        let there = store.galaxy(analytics.id).await.unwrap().is_some();
        let made = store.space(ingest.id).await.unwrap().is_some();
        let sales = store.space(sales.id).await.unwrap().unwrap();
        let moved = sales.owner == Owner::Galaxy(analytics.id);
        let none = Err(StoreError::NotFound);
        assert_eq!((made, moved), (answers[1].is_ok(), answers[2].is_ok()));
        if there {
            assert_eq!(answers[0], Err(StoreError::InUse), "round {round}");
            assert!(made || moved, "round {round}");
            for answer in &answers[1..] {
                assert!(*answer == Ok(()) || *answer == none, "round {round}");
            }
        } else {
            assert_eq!(answers, [Ok(()), none.clone(), none], "round {round}");
            assert_eq!(sales.owner, Owner::User(ada.id));
        }
    }
}

/// Fifty times, an offer is accepted twice, withdrawn, and its space deleted
/// at once: one of them wins, and the rows agree with it.
pub async fn an_offer_is_accepted_once<S: Store + Clone + 'static>(store: &S) {
    let (gown, bob) = (user("gown"), user("bob"));
    for u in [&gown, &bob] {
        store.insert_user(u).await.unwrap();
    }
    let analytics = galaxy("analytics");
    let owner = galaxy_member(&analytics, Principal::User(gown.id), "owner");
    store.insert_galaxy(&analytics, &owner, 9).await.unwrap();
    for round in 0..50 {
        let ingest = Space {
            owner: Owner::Galaxy(analytics.id),
            ..space(&format!("ingest{round}"), &gown)
        };
        let id = ingest.id;
        store
            .insert_space_in_galaxy(&ingest, gown.id)
            .await
            .unwrap();
        let offer = SpaceOffer {
            space_id: id,
            created_at: T0,
            updated_at: T0,
            revision: 1,
            to_user: bob.id,
            by_user: gown.id,
            expires_at: T0 + OFFER_LASTS_MS,
        };
        store.put_offer(&offer).await.unwrap();
        let won = at_once(4, |n| {
            let store = store.clone();
            async move {
                match n {
                    0 | 1 => match store
                        .move_space(
                            id,
                            1,
                            MoveTo::Offered(bob.id),
                            T0 + 1,
                            &super::move_events(id),
                        )
                        .await
                    {
                        Ok(moved) => {
                            assert_eq!(moved.space.owner, Owner::User(bob.id));
                            true
                        }
                        Err(StoreError::NotFound | StoreError::Conflict) => false,
                        Err(other) => panic!("{other:?}"),
                    },
                    2 => store.delete_offer(id, None).await.unwrap().is_some(),
                    _ => match store.delete_space_cascade(id, 1).await {
                        Ok(()) => true,
                        Err(StoreError::Conflict) => false,
                        Err(other) => panic!("{other:?}"),
                    },
                }
            }
        })
        .await;
        let accepted = usize::from(won[0]) + usize::from(won[1]);
        assert!(accepted <= 1, "round {round}: {won:?}");
        // The offer went one way: with the space, by a withdrawal, or by
        // the one acceptance.
        assert_eq!(accepted == 1, !won[2] && !won[3], "round {round}: {won:?}");
        assert_eq!(store.offer(id).await.unwrap(), None, "round {round}");
        let read = store.space(id).await.unwrap();
        assert_eq!(read.is_none(), won[3], "round {round}: {won:?}");
        if let Some(read) = read {
            assert_eq!(accepted, 1);
            assert_eq!(read.owner, Owner::User(bob.id));
            assert_eq!(read.revision, 2);
            assert_eq!(store.list_access_rules(id).await.unwrap(), []);
        }
    }
}

/// Fifty times, two spaces mount one volume to write at once: one of them
/// does (GX-24).
pub async fn two_writers_at_once_are_one<S: Store + Clone + 'static>(store: &S) {
    let (ada, analytics) = volumes::storage(store, "analytics", 99, 1000).await;
    let mut spaces = Vec::new();
    for name in ["ingest", "board"] {
        spaces.push(volumes::space_on(store, &analytics, &ada, name, "units").await);
    }
    for round in 0..50 {
        let data = volumes::volume(&analytics, &format!("v{round}"), 1);
        let data = volumes::ready(store, &data).await;
        let answers = at_once(2, |n| {
            let (store, space) = (store.clone(), spaces[n].clone());
            let mount = volumes::mount(data.id, space.id, false);
            async move { store.put_mount(&mount, space.revision).await }
        })
        .await;
        let refused = answers
            .iter()
            .filter(|answer| **answer == Err(StoreError::WriterTaken))
            .count();
        assert_eq!(refused, 1, "round {round}: {answers:?}");
        let mounts = store.mounts_of_volume(data.id).await.unwrap();
        assert_eq!(mounts.len(), 1, "round {round}");
        for (n, answer) in answers.into_iter().enumerate() {
            let Ok(now) = answer else { continue };
            assert_eq!(mounts[0].space_id, now.id);
            spaces[n] = store
                .delete_mount(data.id, now.id, now.revision, T0)
                .await
                .unwrap();
        }
    }
}

/// Fifty times, a volume is deleted while two spaces mount it: no space
/// mounts a volume that is deleted (GX-30).
pub async fn a_volume_deleted_while_it_is_mounted<S: Store + Clone + 'static>(store: &S) {
    let (ada, analytics) = volumes::storage(store, "analytics", 99, 1000).await;
    let mut spaces = Vec::new();
    for name in ["ingest", "board"] {
        spaces.push(volumes::space_on(store, &analytics, &ada, name, "units").await);
    }
    for round in 0..50 {
        let data = volumes::volume(&analytics, &format!("v{round}"), 1);
        let data = volumes::ready(store, &data).await;
        let answers = at_once(3, |n| {
            let (store, id, is) = (store.clone(), data.id, data.revision);
            let space = spaces[n.min(1)].clone();
            async move {
                if n == 2 {
                    store.delete_volume(id, is, T0 + 9, T0).await.map(|_| None)
                } else {
                    let mount = volumes::mount(id, space.id, true);
                    store.put_mount(&mount, space.revision).await.map(Some)
                }
            }
        })
        .await;
        let state = store.volume(data.id).await.unwrap().unwrap().state;
        let mounts = store.mounts_of_volume(data.id).await.unwrap();
        if answers[2].is_ok() {
            assert_eq!(state, VolumeState::Deleting, "round {round}");
            assert_eq!(mounts, [], "round {round}: {answers:?}");
            for answer in &answers[..2] {
                assert_eq!(*answer, Err(StoreError::Conflict), "round {round}");
            }
        } else {
            assert_eq!(answers[2], Err(StoreError::InUse), "round {round}");
            assert_eq!(state, VolumeState::Ready, "round {round}");
            // The delete is refused by one of them; both come through.
            assert_eq!(mounts.len(), 2, "round {round}: {answers:?}");
        }
        for (n, answer) in answers.into_iter().take(2).enumerate() {
            let Ok(Some(now)) = answer else { continue };
            spaces[n] = store
                .delete_mount(data.id, now.id, now.revision, T0)
                .await
                .unwrap();
        }
    }
}

/// Twenty writers at once ask for quotas in two galaxies, some with a new
/// volume and some with a larger one: neither the bound of a galaxy nor the
/// room for all volumes is passed (GX-49, GX-67).
pub async fn quotas_together_never_pass_the_bound<S: Store + Clone + 'static>(store: &S) {
    for round in 0..10 {
        let mut galaxies = Vec::new();
        let mut small = Vec::new();
        for name in ["one", "two"] {
            let (_, made) = volumes::storage(store, &format!("{name}{round}"), 99, 60).await;
            for n in 0..5 {
                let new = volumes::volume(&made, &format!("small{n}"), 1);
                small.push(volumes::ready(store, &new).await);
            }
            galaxies.push(made);
        }
        // What the earlier rounds left counts too.
        let before = 100 * round;
        let room = u64::try_from(before + 100).unwrap();
        let answers = at_once(20, |n| {
            let store = store.clone();
            let new = volumes::volume(&galaxies[n % 2], &format!("new{n}"), 10);
            let old = small[n % 10].clone();
            async move {
                if n < 10 {
                    store.insert_volume(&new, Some(room)).await
                } else {
                    let resized = store.resize_volume(old.id, old.revision, 11, Some(room), T0);
                    resized.await.map(|_| ())
                }
            }
        })
        .await;
        let mut together = 0;
        for made in &galaxies {
            let used = store.galaxy_counts(made.id).await.unwrap().quota_used;
            assert!(used <= 60, "round {round}: {used}");
            together += used;
        }
        // The ten small volumes, and nine requests of ten bytes each.
        assert_eq!(together, 100, "round {round}: {answers:?}");
        let done = answers.iter().filter(|answer| answer.is_ok()).count();
        assert_eq!(done, 9, "round {round}: {answers:?}");
        for refused in answers.into_iter().filter_map(Result::err) {
            let full = StoreError::AtLimit {
                bound: "volume_quota",
                max: 60,
            };
            assert!([StoreError::NoRoom, full].contains(&refused), "{refused:?}");
        }
    }
}

/// Eight `podman` volumes of one backend are given their groups at once, and
/// eight of `systemd` report one group at once: no group has two volumes.
pub async fn volumes_made_at_once_share_no_group<S: Store + Clone + 'static>(store: &S) {
    let (_, analytics) = volumes::storage(store, "analytics", 99, 1000).await;
    for round in 0..5 {
        let mut made = Vec::new();
        for n in 0..16 {
            let mut new = volumes::volume(&analytics, &format!("v{round}-{n}"), 1);
            if n < 8 {
                new.kind = "podman".to_owned();
                new.backend = Some("gpu".to_owned());
            }
            store.insert_volume(&new, None).await.unwrap();
            made.push(new.id);
        }
        let answers = at_once(16, |n| {
            let (store, id) = (store.clone(), made[n]);
            async move {
                if n < 8 {
                    return store.allocate_volume_group(id, 61, 68).await;
                }
                let step = VolumeStep::Made {
                    group_id: Some(70),
                    project_id: None,
                };
                let step = store.step_volume(id, VolumeState::Creating, step, T0);
                step.await.map(|_| Some(70))
            }
        })
        .await;
        let mut given: Vec<_> = answers[..8].iter().map(|a| a.clone().unwrap()).collect();
        given.sort_unstable();
        assert_eq!(given, (61..69).map(Some).collect::<Vec<_>>());
        let one = answers[8..].iter().filter(|answer| answer.is_ok()).count();
        assert_eq!(one, 1, "round {round}: {answers:?}");
        for answer in answers[8..].iter().filter(|answer| answer.is_err()) {
            assert_eq!(*answer, Err(StoreError::VolumeIdTaken), "round {round}");
        }
        for id in made {
            let now = store.volume(id).await.unwrap().unwrap();
            if now.state == VolumeState::Creating {
                let failed = store.step_volume(id, now.state, VolumeStep::Abandoned, T0);
                failed.await.unwrap();
                let gone = store.step_volume(id, VolumeState::Removing, VolumeStep::Removed, T0);
                gone.await.unwrap();
            } else {
                store.delete_volume(id, 2, T0, T0).await.unwrap();
                for (from, step) in [
                    (VolumeState::Deleting, VolumeStep::Remove),
                    (VolumeState::Removing, VolumeStep::Removed),
                ] {
                    store.step_volume(id, from, step, T0).await.unwrap();
                }
            }
        }
    }
}

/// Fifty times, sharing is turned off while a second space begins to write:
/// a volume whose writers are not shared has one (GX-24).
pub async fn sharing_turned_off_under_a_second_writer<S: Store + Clone + 'static>(store: &S) {
    let (ada, analytics) = volumes::storage(store, "analytics", 99, 1000).await;
    let mut spaces = Vec::new();
    for name in ["ingest", "board"] {
        spaces.push(volumes::space_on(store, &analytics, &ada, name, "units").await);
    }
    for round in 0..50 {
        let data = Volume {
            shared_writers: true,
            ..volumes::volume(&analytics, &format!("v{round}"), 1)
        };
        let data = volumes::ready(store, &data).await;
        let first = volumes::mount(data.id, spaces[0].id, false);
        spaces[0] = store.put_mount(&first, spaces[0].revision).await.unwrap();
        let answers = at_once(2, |n| {
            let (store, id, is) = (store.clone(), data.id, data.revision);
            let space = spaces[1].clone();
            async move {
                if n == 0 {
                    let off = store.set_shared_writers(id, is, false, T0);
                    return off.await.map(|_| None);
                }
                let second = volumes::mount(id, space.id, false);
                store.put_mount(&second, space.revision).await.map(Some)
            }
        })
        .await;
        let shared = store.volume(data.id).await.unwrap().unwrap().shared_writers;
        let writers = store.mounts_of_volume(data.id).await.unwrap().len();
        if shared {
            assert_eq!(answers[0], Err(StoreError::Conflict), "round {round}");
            assert_eq!(writers, 2, "round {round}: {answers:?}");
        } else {
            assert_eq!(answers[1], Err(StoreError::WriterTaken), "round {round}");
            assert_eq!(writers, 1, "round {round}: {answers:?}");
        }
        for space in &mut spaces {
            let ended = store.delete_mount(data.id, space.id, space.revision + 1, T0);
            if let Ok(now) = ended.await {
                *space = now;
            }
            let ended = store.delete_mount(data.id, space.id, space.revision, T0);
            if let Ok(now) = ended.await {
                *space = now;
            }
        }
        assert_eq!(store.mounts_of_volume(data.id).await.unwrap(), []);
    }
}

/// Fifty times, a volume is restored by one node at the last moment of its
/// hold while another, whose clock is a little ahead, begins to remove it:
/// one of them does, and a volume that is `ready` is not removed (GX-30).
pub async fn a_volume_restored_at_the_end_of_its_hold<S: Store + Clone + 'static>(store: &S) {
    let (_, analytics) = volumes::storage(store, "analytics", 99, 1000).await;
    let held = T0 + 1000;
    for round in 0..50 {
        let data = volumes::volume(&analytics, &format!("v{round}"), 1);
        let data = volumes::ready(store, &data).await;
        let data = store
            .delete_volume(data.id, data.revision, held, T0)
            .await
            .unwrap();
        let answers = at_once(2, |n| {
            let (store, id, is) = (store.clone(), data.id, data.revision);
            async move {
                if n == 0 {
                    return store.restore_volume(id, is, held - 1).await;
                }
                let step = VolumeStep::Remove;
                let from = VolumeState::Deleting;
                store.step_volume(id, from, step, held).await
            }
        })
        .await;
        let state = store.volume(data.id).await.unwrap().unwrap().state;
        let (done, refused) = match state {
            VolumeState::Ready => (&answers[0], &answers[1]),
            VolumeState::Removing => (&answers[1], &answers[0]),
            other => panic!("round {round}: {other:?}, {answers:?}"),
        };
        assert!(done.is_ok(), "round {round}: {answers:?}");
        assert_eq!(*refused, Err(StoreError::Conflict), "round {round}");
    }
}

/// Fifty times, a space leaves its galaxy while it mounts a volume of it: a
/// space has mounts of its own galaxy's volumes alone (GX-24).
pub async fn a_mount_under_a_move_of_its_space<S: Store + Clone + 'static>(store: &S) {
    let (ada, analytics) = volumes::storage(store, "analytics", 99, 1000).await;
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let data = volumes::volume(&analytics, "data", 1);
    let data = volumes::ready(store, &data).await;
    for round in 0..50 {
        let name = format!("s{round}");
        let sp = volumes::space_on(store, &analytics, &ada, &name, "units").await;
        let offer = SpaceOffer {
            space_id: sp.id,
            created_at: T0,
            updated_at: T0,
            revision: 1,
            to_user: bob.id,
            by_user: ada.id,
            expires_at: T0 + OFFER_LASTS_MS,
        };
        store.put_offer(&offer).await.unwrap();
        let answers = at_once(2, |n| {
            let (store, sp, to) = (store.clone(), sp.clone(), MoveTo::Offered(bob.id));
            let mount = volumes::mount(data.id, sp.id, true);
            async move {
                if n == 0 {
                    return store.put_mount(&mount, sp.revision).await.map(|_| ());
                }
                let events = super::move_events(sp.id);
                let moved = store.move_space(sp.id, sp.revision, to, T0, &events);
                moved.await.map(|_| ())
            }
        })
        .await;
        let owner = store.space(sp.id).await.unwrap().unwrap().owner;
        let mounts = store.mounts_of_space(sp.id).await.unwrap().len();
        let no = Err(StoreError::Conflict);
        if owner == Owner::Galaxy(analytics.id) {
            assert_eq!(answers, [Ok(()), no], "round {round}");
            assert_eq!(mounts, 1, "round {round}");
        } else {
            assert_eq!(answers, [no, Ok(())], "round {round}");
            assert_eq!(mounts, 0, "round {round}");
        }
    }
}

/// Fifty times, a space goes to another backend while it mounts a volume: a
/// space is on the backend that keeps what it mounts (GX-24).
pub async fn a_mount_under_a_change_of_the_backend<S: Store + Clone + 'static>(store: &S) {
    let (ada, analytics) = volumes::storage(store, "analytics", 99, 1000).await;
    let data = volumes::volume(&analytics, "data", 1);
    let data = volumes::ready(store, &data).await;
    let sp = volumes::space_on(store, &analytics, &ada, "ingest", "units").await;
    let mut is = sp.revision;
    for round in 0..50 {
        let answers = at_once(2, |n| {
            let (store, id) = (store.clone(), sp.id);
            let mount = volumes::mount(data.id, id, true);
            async move {
                if n == 0 {
                    store.put_mount(&mount, is).await.map(|_| ())
                } else {
                    store.set_space_backend(id, "units", "local").await
                }
            }
        })
        .await;
        let backend = store.space(sp.id).await.unwrap().unwrap().backend;
        let mounts = store.mounts_of_space(sp.id).await.unwrap().len();
        let no = Err(StoreError::Invalid(VOLUME_ON_ANOTHER_BACKEND));
        if backend.as_deref() == Some("units") {
            assert_eq!(answers, [Ok(()), no], "round {round}");
            assert_eq!(mounts, 1, "round {round}");
            let ended = store.delete_mount(data.id, sp.id, is + 1, T0).await;
            is = ended.unwrap().revision;
        } else {
            assert_eq!(answers, [no, Ok(())], "round {round}");
            assert_eq!(mounts, 0, "round {round}");
            let back = store.set_space_backend(sp.id, "local", "units");
            back.await.unwrap();
        }
    }
}

/// Round after round, a space's Cargo cache is emptied many times at once:
/// each answer is a generation of its own, and the last of them is stored.
pub async fn two_clearings_at_once_give_two_generations<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let mut before = 0;
    for round in Rounds::new() {
        let mut answers = at_once(WRITERS, |_| {
            let store = store.clone();
            async move { store.next_cargo_cache_generation(sales.id).await.unwrap() }
        })
        .await;
        answers.sort_unstable();
        let after = before + WRITERS as u64;
        let want: Vec<u64> = (before + 1..=after).collect();
        assert_eq!(answers, want, "round {round}");
        assert_eq!(store.cargo_cache_generation(sales.id).await.unwrap(), after);
        before = after;
    }
}
