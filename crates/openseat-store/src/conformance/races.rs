//! Races, round after round, over the rules that the SQLite store keeps
//! by having one writer: a second database with writers at once must keep
//! them by its own guards. Each case runs its writers on tasks of their
//! own, let go at the same moment, so that a store with several
//! connections races them for real.

use super::concurrency::{Rounds, at_once};
use super::integrations::{attachment_of, connection, grant_of, integration};
use super::runs::{job_plan, output, run};
use super::{T0, bundle, deployment, device_code, space, user, version};
use crate::model::{
    DeploymentState, DevicePoll, DeviceStart, DeviceStartLimit, SamlCaps, SamlRequest, Source,
    SpaceKind,
};
use crate::repo::{Store, StoreError};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::runs::{RunState, RunTrigger};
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
        assert!(
            (1..=5).contains(&waiting.len()),
            "round {round}: {} wait in all",
            waiting.len()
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
///
/// Not in [`super::run`]: the SQLite store fails it today, also with one
/// writer. `spaces.active_version_id` is not a declared reference, and
/// neither an activation nor `update_space` checks that the version
/// exists, so a version deleted first can be made active after.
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
            (Ok(()), Err(StoreError::InUse))
            | (Err(StoreError::InUse | StoreError::NotFound), Ok(())) => {}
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
        };
        let owner = attachment_of(&team, &github, AttachedAs::Owner, &bob);
        let answers = at_once(8, |n| {
            let store = store.clone();
            let (source, owner) = (source.clone(), owner.clone());
            async move {
                if n % 2 == 0 {
                    (true, store.put_source(&source).await.map(|_| ()))
                } else {
                    (false, store.put_attachment(&owner).await)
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
        store.put_attachment(&viewer).await.unwrap();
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
            async move {
                if n > 0 {
                    store.put_grant(&grant).await
                } else if detach {
                    store
                        .delete_attachment(space, integration)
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
