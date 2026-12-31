//! Runs, outputs and the pointer to a space's current output.

use super::{T0, bundle, deployment, space, user, version};
use crate::model::{
    Admitted, Bundle, DeploymentState, EndWrites, Ended, MailKind, NodeId, Output, Run, RunGate,
    Space, SpaceKind, StrayUnit, TakeGate, Taken, User, Version,
};
use crate::repo::{Store, StoreError};
use openseat_types::ErrorCode;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::id::{InstanceId, OutputId, RunId, VersionId};
use openseat_types::plan::VersionPlan;
use openseat_types::settings::Concurrency;

pub fn job_plan() -> VersionPlan {
    serde_json::from_value(serde_json::json!({
        "kind": "job",
        "plan_version": 1,
        "environment": null,
        "run": {
            "command": ["{tool:quarto}/quarto", "render", "--output-dir", "{output}"],
            "env": { "HOME": "/tmp/home" },
            "workdir": "copy",
            "loopback": false
        },
        "outputs": { "index": "index.html" },
        "run_on_deploy": true
    }))
    .expect("a valid job plan")
}

pub fn run(of: &Version, by: &User) -> Run {
    Run {
        id: RunId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        space_id: of.space_id,
        version_id: of.id,
        version_number: of.number,
        trigger: RunTrigger::Api,
        retry_of: None,
        attempt: 1,
        requested_by: Some(by.id),
        state: RunState::Queued,
        not_before: None,
        exit_code: None,
        reason: None,
        message: None,
        started_at: None,
        finished_at: None,
        instance_id: None,
        time_limit: None,
        node_id: "node-1".to_owned(),
        scheduled_for: None,
        params: None,
        params_given: false,
        variant: String::new(),
        has_deadline: false,
        hook_id: None,
    }
}

pub fn output(of: &Run) -> Output {
    Output {
        id: of.id.to_string().parse::<OutputId>().expect("an id"),
        created_at: T0,
        space_id: of.space_id,
        run_id: of.id,
        version_id: of.version_id,
        version_number: of.version_number,
        size: 1234,
        file_count: 3,
        index_file: "index.html".to_owned(),
        superseded_at: None,
        variant: of.variant.clone(),
    }
}

struct World {
    ada: User,
    report: Space,
    files: Bundle,
    one: Version,
}

async fn world<S: Store>(store: &S) -> World {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut report = space("report", &ada);
    report.kind = SpaceKind::Job;
    report.content_type = "quarto".to_owned();
    store.insert_space(&report).await.unwrap();
    assert_eq!(
        store.space(report.id).await.unwrap().unwrap().kind,
        SpaceKind::Job
    );
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut one = version(&files);
    one.plan = job_plan();
    let one = store.insert_version(&one).await.unwrap();
    World {
        ada,
        report,
        files,
        one,
    }
}

async fn finished<S: Store>(store: &S, of: &Version, by: &User) -> Run {
    let mut row = run(of, by);
    store.insert_run(&row).await.unwrap();
    row.state = RunState::Succeeded;
    row.exit_code = Some(0);
    row.finished_at = Some(T0 + 5);
    store.update_run(&row, RunState::Queued).await.unwrap()
}

pub async fn a_job_plan_is_stored_as_it_is<S: Store>(store: &S) {
    let w = world(store).await;
    let stored = store.version(w.one.id).await.unwrap().unwrap();
    assert_eq!(stored.plan, job_plan());
    assert!(stored.plan.is_job());
    // A service plan beside it still reads as one.
    let service = store.insert_version(&version(&w.files)).await.unwrap();
    let stored = store.version(service.id).await.unwrap().unwrap();
    assert!(!stored.plan.is_job());
}

pub async fn runs<S: Store>(store: &S) {
    let w = world(store).await;
    let first = run(&w.one, &w.ada);
    store.insert_run(&first).await.unwrap();
    store.insert_run(&first).await.unwrap();
    assert_eq!(store.run(first.id).await.unwrap(), Some(first.clone()));
    let mut other = first.clone();
    other.attempt = 2;
    assert_eq!(store.insert_run(&other).await, Err(StoreError::Conflict));
    assert_eq!(store.run(RunId::new()).await.unwrap(), None);

    // A run moves by compare-and-set on revision and state.
    let mut started = first.clone();
    started.state = RunState::Running;
    started.started_at = Some(T0 + 1);
    started.updated_at = T0 + 1;
    started.instance_id = Some(InstanceId::new());
    started.time_limit = Some(3_600_000);
    let started = store.update_run(&started, RunState::Queued).await.unwrap();
    assert_eq!(started.revision, 2);
    assert_eq!(started.time_limit, Some(3_600_000));
    assert_eq!(
        store.update_run(&first, RunState::Queued).await,
        Err(StoreError::Conflict),
        "a stale revision"
    );
    let mut wrong_state = started.clone();
    wrong_state.state = RunState::Cancelled;
    assert_eq!(
        store.update_run(&wrong_state, RunState::Queued).await,
        Err(StoreError::Conflict),
        "the state it was expected to leave is not its state"
    );
    let mut failed = started.clone();
    failed.state = RunState::Failed;
    failed.exit_code = Some(3);
    failed.reason = Some(ErrorCode::RunFailed);
    failed.message = Some("the run exited with code 3".to_owned());
    failed.finished_at = Some(T0 + 9);
    let failed = store.update_run(&failed, RunState::Running).await.unwrap();
    assert_eq!(store.run(first.id).await.unwrap(), Some(failed.clone()));
    let mut unknown = run(&w.one, &w.ada);
    unknown.state = RunState::Running;
    assert_eq!(
        store.update_run(&unknown, RunState::Queued).await,
        Err(StoreError::NotFound)
    );

    // A retry refers to the run it repeats and waits.
    let mut retry = run(&w.one, &w.ada);
    retry.trigger = RunTrigger::Retry;
    retry.retry_of = Some(first.id);
    retry.attempt = 2;
    retry.requested_by = None;
    retry.not_before = Some(T0 + 30_000);
    store.insert_run(&retry).await.unwrap();
    assert_eq!(store.run(retry.id).await.unwrap(), Some(retry.clone()));
    let mut dangling = run(&w.one, &w.ada);
    dangling.retry_of = Some(RunId::new());
    assert_eq!(store.insert_run(&dangling).await, Err(StoreError::InUse));

    assert_eq!(store.list_unfinished_runs().await.unwrap(), [retry.clone()]);
    // Those of one space only (C119).
    assert_eq!(
        store.list_unfinished_runs_of(w.report.id).await.unwrap(),
        [retry.clone()]
    );
    assert_eq!(
        store
            .list_unfinished_runs_of(openseat_types::id::SpaceId::new())
            .await
            .unwrap(),
        []
    );
    let listed = store.list_runs(w.report.id, None, 10).await.unwrap();
    assert_eq!(listed, [retry.clone(), failed.clone()]);
    let page = store
        .list_runs(w.report.id, Some(retry.id), 10)
        .await
        .unwrap();
    assert_eq!(page, [failed]);
    assert_eq!(
        store.list_runs(w.report.id, None, 1).await.unwrap().len(),
        1
    );

    // A deployment records the run it started.
    let mut deploy = deployment(&w.files, &w.ada);
    store.lock_space(&deploy).await.unwrap();
    store.set_deployment_run(deploy.id, retry.id).await.unwrap();
    let stored = store.deployment(deploy.id).await.unwrap().unwrap();
    assert_eq!(stored.run_id, Some(retry.id));
    assert_eq!(stored.revision, 1);
    // Later updates of the deployment leave it.
    deploy = stored;
    deploy.state = crate::model::DeploymentState::Starting;
    let moved = store
        .update_deployment(&deploy, crate::model::DeploymentState::Queued)
        .await
        .unwrap();
    assert_eq!(moved.run_id, Some(retry.id));
    assert_eq!(
        store
            .set_deployment_run(openseat_types::id::DeploymentId::new(), retry.id)
            .await,
        Err(StoreError::NotFound)
    );

    // The space goes with its runs.
    let now = store.space(w.report.id).await.unwrap().unwrap();
    assert_eq!(
        store.delete_space(w.report.id, now.revision).await,
        Err(StoreError::InUse)
    );
    store
        .delete_space_cascade(w.report.id, now.revision)
        .await
        .unwrap();
    assert_eq!(store.run(first.id).await.unwrap(), None);
    assert_eq!(store.run(retry.id).await.unwrap(), None);
}

/// The values of a run (stage 3d), and whether they were given, are kept
/// as they were stored; an update of the run leaves them.
pub async fn a_runs_values_are_kept<S: Store>(store: &S) {
    let w = world(store).await;
    let mut valued = run(&w.one, &w.ada);
    valued.params = serde_json::json!({ "region": "north", "year": 2026, "rate": 2.0 })
        .as_object()
        .cloned();
    valued.params_given = true;
    store.insert_run(&valued).await.unwrap();
    assert_eq!(store.run(valued.id).await.unwrap(), Some(valued.clone()));
    let mut cancelled = valued.clone();
    cancelled.state = RunState::Cancelled;
    cancelled.finished_at = Some(T0 + 2);
    let cancelled = store
        .update_run(&cancelled, RunState::Queued)
        .await
        .unwrap();
    assert_eq!(cancelled.params, valued.params);
    assert!(cancelled.params_given);
}

pub async fn outputs_and_the_pointer<S: Store>(store: &S) {
    let w = world(store).await;
    assert_eq!(store.current_output(w.report.id, "").await.unwrap(), None);

    // A deployment of a document: the version becomes active and its
    // output current in one update.
    let render = finished(store, &w.one, &w.ada).await;
    let first = output(&render);
    store.insert_output(&first).await.unwrap();
    store.insert_output(&first).await.unwrap();
    assert_eq!(store.output(first.id).await.unwrap(), Some(first.clone()));
    let mut next = w.report.clone();
    next.active_version_id = Some(w.one.id);
    next.title = Some("Quarterly".to_owned());
    next.updated_at = T0 + 10;
    let mut stale = next.clone();
    stale.revision += 5;
    assert_eq!(
        store.activate_job_version(&stale, Some(first.id)).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(store.current_output(w.report.id, "").await.unwrap(), None);
    let activated = store
        .activate_job_version(&next, Some(first.id))
        .await
        .unwrap();
    let now = store.space(w.report.id).await.unwrap().unwrap();
    assert_eq!(now, activated);
    assert_eq!(now.revision, w.report.revision + 1);
    assert_eq!(now.active_version_id, Some(w.one.id));
    assert_eq!(now.title.as_deref(), Some("Quarterly"));
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(first.clone())
    );

    // An update of the space's other columns leaves the pointer.
    let mut renamed = now.clone();
    renamed.title = Some("Report".to_owned());
    let now = store.update_space(&renamed).await.unwrap();
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(first.clone())
    );

    // A later run of the active version publishes, and the output it
    // replaces is marked.
    let again = finished(store, &w.one, &w.ada).await;
    let second = output(&again);
    store.insert_output(&second).await.unwrap();
    assert!(store.publish_output(second.id, T0 + 20).await.unwrap());
    assert!(
        store.publish_output(second.id, T0 + 21).await.unwrap(),
        "asking again is fine"
    );
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(second.clone())
    );
    assert_eq!(
        store.output(first.id).await.unwrap().unwrap().superseded_at,
        Some(T0 + 20)
    );
    let after = store.space(w.report.id).await.unwrap().unwrap();
    assert_eq!(
        after.revision, now.revision,
        "publishing does not make a person's edit of the space conflict"
    );
    assert_eq!(
        store.list_outputs(w.report.id).await.unwrap(),
        [
            second.clone(),
            Output {
                superseded_at: Some(T0 + 20),
                ..first.clone()
            }
        ]
    );
    // Inserting the first again, as a repeat after an unknown outcome,
    // still succeeds although it was superseded since.
    store.insert_output(&first).await.unwrap();

    // A new version without a render: active, nothing served.
    let two = store.insert_version(&version(&w.files)).await.unwrap();
    let mut next = after.clone();
    next.active_version_id = Some(two.id);
    next.updated_at = T0 + 30;
    let after = store.activate_job_version(&next, None).await.unwrap();
    assert_eq!(store.current_output(w.report.id, "").await.unwrap(), None);
    assert_eq!(
        store
            .output(second.id)
            .await
            .unwrap()
            .unwrap()
            .superseded_at,
        Some(T0 + 30)
    );

    // A rollback makes an earlier output current again.
    let mut next = after.clone();
    next.active_version_id = Some(w.one.id);
    next.updated_at = T0 + 40;
    let after = store
        .activate_job_version(&next, Some(first.id))
        .await
        .unwrap();
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(first.clone()),
        "current again, so no longer marked as superseded"
    );

    // The current output cannot be deleted; another can.
    assert_eq!(store.delete_output(first.id).await, Err(StoreError::InUse));
    store.delete_output(second.id).await.unwrap();
    store.delete_output(second.id).await.unwrap();
    assert_eq!(store.output(second.id).await.unwrap(), None);
    assert_eq!(
        store.publish_output(second.id, T0).await,
        Err(StoreError::NotFound)
    );
    // An output of another space cannot become this one's.
    let other = space("other", &w.ada);
    store.insert_space(&other).await.unwrap();
    assert_eq!(
        store.activate_job_version(&other, Some(first.id)).await,
        Err(StoreError::NotFound)
    );
    // One run has one output.
    let mut twice = first.clone();
    twice.id = OutputId::new();
    assert!(store.insert_output(&twice).await.is_err());

    store
        .delete_space_cascade(w.report.id, after.revision)
        .await
        .unwrap();
    assert_eq!(store.output(first.id).await.unwrap(), None);
}

/// Rule 3 of publishing: an old run that finishes late never replaces
/// newer output, and a run of a version that is no longer active never
/// publishes.
pub async fn an_old_run_never_replaces_newer_output<S: Store>(store: &S) {
    let w = world(store).await;
    let mut next = w.report.clone();
    next.active_version_id = Some(w.one.id);
    let report = store.activate_job_version(&next, None).await.unwrap();
    // Two runs of one version; the later one finishes first.
    let early = finished(store, &w.one, &w.ada).await;
    let late = finished(store, &w.one, &w.ada).await;
    assert!(early.id < late.id);
    let of_late = output(&late);
    store.insert_output(&of_late).await.unwrap();
    assert!(store.publish_output(of_late.id, T0 + 1).await.unwrap());
    let of_early = output(&early);
    store.insert_output(&of_early).await.unwrap();
    assert!(!store.publish_output(of_early.id, T0 + 2).await.unwrap());
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(of_late.clone())
    );
    assert_eq!(
        store
            .output(of_early.id)
            .await
            .unwrap()
            .unwrap()
            .superseded_at,
        None,
        "it never was current"
    );

    // A new version becomes active while a run of the old one is going.
    let two = store.insert_version(&version(&w.files)).await.unwrap();
    let straggler = finished(store, &w.one, &w.ada).await;
    let mut next = report.clone();
    next.active_version_id = Some(two.id);
    next.updated_at = T0 + 3;
    store
        .activate_job_version(&next, Some(of_late.id))
        .await
        .unwrap();
    let of_straggler = output(&straggler);
    store.insert_output(&of_straggler).await.unwrap();
    assert!(!store.publish_output(of_straggler.id, T0 + 4).await.unwrap());
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(of_late)
    );

    // Many at once: whatever the order, the newest wins.
    let mut ids = Vec::new();
    for _ in 0..8 {
        let row = finished(store, &two, &w.ada).await;
        let out = output(&row);
        store.insert_output(&out).await.unwrap();
        ids.push(out.id);
    }
    let newest = *ids.last().unwrap();
    let mut shuffled = ids.clone();
    shuffled.swap(0, 7);
    shuffled.swap(2, 5);
    let p = |n: usize| store.publish_output(shuffled[n], T0 + 5);
    let results = tokio::join!(p(0), p(1), p(2), p(3), p(4), p(5), p(6), p(7));
    let results = [
        results.0, results.1, results.2, results.3, results.4, results.5, results.6, results.7,
    ];
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(
        store
            .current_output(w.report.id, "")
            .await
            .unwrap()
            .unwrap()
            .id,
        newest
    );
}

pub async fn a_cancelled_runs_output_is_not_published<S: Store>(store: &S) {
    let w = world(store).await;
    let mut next = w.report.clone();
    next.active_version_id = Some(w.one.id);
    store.activate_job_version(&next, None).await.unwrap();

    // A run marked cancelled while it went, whose output was stored just
    // before: the decision to publish sees the mark.
    let mut going = run(&w.one, &w.ada);
    store.insert_run(&going).await.unwrap();
    going.state = RunState::Running;
    going.started_at = Some(T0 + 1);
    let going = store.update_run(&going, RunState::Queued).await.unwrap();
    let mut marked = going.clone();
    marked.reason = Some(ErrorCode::RunCancelled);
    store.update_run(&marked, RunState::Running).await.unwrap();
    let of_cancelled = output(&going);
    store.insert_output(&of_cancelled).await.unwrap();
    assert!(!store.publish_output(of_cancelled.id, T0 + 2).await.unwrap());
    assert_eq!(store.current_output(w.report.id, "").await.unwrap(), None);

    // Another run's output is published.
    let done = finished(store, &w.one, &w.ada).await;
    let of_done = output(&done);
    store.insert_output(&of_done).await.unwrap();
    assert!(store.publish_output(of_done.id, T0 + 3).await.unwrap());
}

pub async fn pruning_runs<S: Store>(store: &S) {
    let w = world(store).await;
    let mut all = Vec::new();
    for _ in 0..6 {
        all.push(finished(store, &w.one, &w.ada).await);
    }
    // The oldest has an output that is still stored; the second is what a
    // retry and a deployment refer to.
    store.insert_output(&output(&all[0])).await.unwrap();
    let mut retry = run(&w.one, &w.ada);
    retry.retry_of = Some(all[1].id);
    retry.attempt = 2;
    store.insert_run(&retry).await.unwrap();
    let deploy = deployment(&w.files, &w.ada);
    store.lock_space(&deploy).await.unwrap();
    store
        .set_deployment_run(deploy.id, all[1].id)
        .await
        .unwrap();

    // Seven runs; the newest three are kept: the waiting retry and two
    // finished ones. Of the four older ones, the one with an output stays.
    let pruned = store.prune_runs(w.report.id, 3, T0 + 50).await.unwrap();
    assert_eq!(pruned, [all[1].id, all[2].id, all[3].id]);
    let left: Vec<RunId> = store
        .list_runs(w.report.id, None, 50)
        .await
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(left, [retry.id, all[5].id, all[4].id, all[0].id]);
    assert_eq!(store.run(retry.id).await.unwrap().unwrap().retry_of, None);
    assert_eq!(
        store.deployment(deploy.id).await.unwrap().unwrap().run_id,
        None
    );
    assert_eq!(store.prune_runs(w.report.id, 3, T0 + 51).await.unwrap(), []);
    // A run that is not over is never pruned, however many are newer.
    assert_eq!(
        store
            .prune_runs(w.report.id, 0, T0 + 52)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(store.run(retry.id).await.unwrap().is_some());
    assert!(store.run(all[0].id).await.unwrap().is_some());
}

/// Units that may still run after their run is over: kept until they are
/// known to be gone or their time has passed.
pub async fn stray_units<S: Store>(store: &S) {
    let w = world(store).await;
    let unit = |until| StrayUnit {
        run_id: RunId::new(),
        space_id: w.report.id,
        instance_id: InstanceId::new(),
        until,
    };
    let (early, late) = (unit(T0 + 100), unit(T0 + 1_000));
    store.put_stray_unit(&early, T0).await.unwrap();
    store.put_stray_unit(&late, T0).await.unwrap();
    assert_eq!(
        store.stray_units(w.report.id, T0).await.unwrap(),
        vec![early.clone(), late.clone()]
    );
    // Past its time a unit no longer counts.
    assert_eq!(
        store.stray_units(w.report.id, T0 + 100).await.unwrap(),
        vec![late.clone()]
    );
    // Recorded again for the same run: replaced.
    let longer = StrayUnit {
        until: T0 + 5_000,
        ..late.clone()
    };
    store.put_stray_unit(&longer, T0 + 200).await.unwrap();
    assert_eq!(
        store.stray_units(w.report.id, T0).await.unwrap(),
        vec![longer.clone()],
        "the record past its time was deleted"
    );
    store.delete_stray_unit(longer.run_id).await.unwrap();
    assert!(store.stray_units(w.report.id, T0).await.unwrap().is_empty());
}

/// A variant's output (stage 3d): published by the rule of the default's,
/// and only while the variant has the complete values the run used (C8,
/// C30). The default's pointer is not touched.
pub async fn a_variant_publishes_only_with_its_present_values<S: Store>(store: &S) {
    use openseat_types::params::{ParamDecls, VariantName};
    use openseat_types::settings::VariantSettings;
    let w = world(store).await;
    let decls: ParamDecls = serde_json::from_value(serde_json::json!({
        "region": { "type": "string", "default": "EMEA" },
        "year": { "type": "integer", "default": 2026 }
    }))
    .unwrap();
    let mut one = version(&w.files);
    one.plan = job_plan();
    one.params = decls.clone();
    let one = store.insert_version(&one).await.unwrap();
    let apac = VariantName::parse("apac").unwrap();
    let with_region = |region: &str| VariantSettings {
        params: [("region".to_owned(), serde_json::json!(region))].into(),
        ..VariantSettings::default()
    };
    let mut next = w.report.clone();
    next.active_version_id = Some(one.id);
    next.settings
        .variants
        .insert(apac.clone(), with_region("APAC"));
    let report = store.activate_job_version(&next, None).await.unwrap();
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        None
    );

    let values = |region: &str, year: i64| {
        serde_json::json!({ "region": region, "year": year })
            .as_object()
            .cloned()
    };
    let variant_run = |region: &str, year: i64| {
        let mut row = run(&one, &w.ada);
        row.variant = "apac".to_owned();
        row.params = values(region, year);
        row
    };
    let end = |mut row: Run| async move {
        store.insert_run(&row).await.unwrap();
        row.state = RunState::Succeeded;
        row.finished_at = Some(T0 + 5);
        let row = store.update_run(&row, RunState::Queued).await.unwrap();
        let out = output(&row);
        store.insert_output(&out).await.unwrap();
        (row, out)
    };

    // Run with the present values: published to the variant only. The
    // first run made is the earliest.
    let early = variant_run("APAC", 2026);
    let (_, of_first) = end(variant_run("APAC", 2026)).await;
    assert_eq!(of_first.variant, "apac");
    assert_eq!(
        store.output(of_first.id).await.unwrap(),
        Some(of_first.clone())
    );
    assert!(store.publish_output(of_first.id, T0 + 6).await.unwrap());
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        Some(of_first.clone())
    );
    assert_eq!(store.current_output(w.report.id, "").await.unwrap(), None);
    assert_eq!(
        store.current_output(w.report.id, "emea").await.unwrap(),
        None
    );
    // A current output of a variant is in use.
    assert_eq!(
        store.delete_output(of_first.id).await,
        Err(StoreError::InUse)
    );

    // Other values than the variant's: not published.
    let (_, of_other) = end(variant_run("AMER", 2026)).await;
    assert!(!store.publish_output(of_other.id, T0 + 7).await.unwrap());
    // An earlier run, finishing late: not published.
    let (_, of_early) = end(early).await;
    assert!(!store.publish_output(of_early.id, T0 + 7).await.unwrap());
    // A cancelled run: not published.
    let mut cancelled = variant_run("APAC", 2026);
    store.insert_run(&cancelled).await.unwrap();
    cancelled.state = RunState::Cancelled;
    cancelled.reason = Some(ErrorCode::RunCancelled);
    let cancelled = store
        .update_run(&cancelled, RunState::Queued)
        .await
        .unwrap();
    let of_cancelled = output(&cancelled);
    store.insert_output(&of_cancelled).await.unwrap();
    assert!(!store.publish_output(of_cancelled.id, T0 + 7).await.unwrap());
    // A later run with the same values replaces the first.
    let (_, of_second) = end(variant_run("APAC", 2026)).await;
    assert!(store.publish_output(of_second.id, T0 + 8).await.unwrap());
    let current = store.current_output(w.report.id, "apac").await.unwrap();
    assert_eq!(current.map(|o| o.id), Some(of_second.id));
    assert_eq!(
        store
            .output(of_first.id)
            .await
            .unwrap()
            .unwrap()
            .superseded_at,
        Some(T0 + 8)
    );
    store.delete_output(of_first.id).await.unwrap();

    // An activation that keeps the values keeps the output.
    let mut same = store.space(report.id).await.unwrap().unwrap();
    same.updated_at = T0 + 9;
    let same = store.update_space(&same).await.unwrap();
    assert!(
        store
            .current_output(w.report.id, "apac")
            .await
            .unwrap()
            .is_some()
    );

    // A default that changes changes the variant's complete values: the
    // variant has no output until a run with the new values publishes.
    let mut two = version(&w.files);
    two.plan = job_plan();
    two.params = serde_json::from_value(serde_json::json!({
        "region": { "type": "string", "default": "EMEA" },
        "year": { "type": "integer", "default": 2027 }
    }))
    .unwrap();
    let two = store.insert_version(&two).await.unwrap();
    let mut moved = same.clone();
    moved.active_version_id = Some(two.id);
    moved.updated_at = T0 + 10;
    let moved = store.activate_job_version(&moved, None).await.unwrap();
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        None
    );
    assert_eq!(
        store
            .output(of_second.id)
            .await
            .unwrap()
            .unwrap()
            .superseded_at,
        Some(T0 + 10),
        "kept in the history"
    );
    // A run of the earlier version with the earlier values never
    // publishes, nor does one of the new version with the old values.
    let (_, of_straggler) = end(variant_run("APAC", 2026)).await;
    assert!(
        !store
            .publish_output(of_straggler.id, T0 + 11)
            .await
            .unwrap()
    );
    let mut stale = run(&two, &w.ada);
    stale.variant = "apac".to_owned();
    stale.params = values("APAC", 2026);
    let (_, of_stale) = end(stale).await;
    assert!(!store.publish_output(of_stale.id, T0 + 11).await.unwrap());
    let mut fresh = run(&two, &w.ada);
    fresh.variant = "apac".to_owned();
    fresh.params = values("APAC", 2027);
    let (_, of_fresh) = end(fresh).await;
    assert!(store.publish_output(of_fresh.id, T0 + 12).await.unwrap());

    // The variant's own values change, by a write of the settings.
    let mut changed = store.space(moved.id).await.unwrap().unwrap();
    changed
        .settings
        .variants
        .insert(apac.clone(), with_region("AMER"));
    changed.updated_at = T0 + 13;
    let changed = store.update_space(&changed).await.unwrap();
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        None
    );
    // A variant that left the settings is not published to.
    let mut gone = changed.clone();
    gone.settings.variants.clear();
    gone.updated_at = T0 + 14;
    store.update_space(&gone).await.unwrap();
    let mut amer = run(&two, &w.ada);
    amer.variant = "apac".to_owned();
    amer.params = values("AMER", 2027);
    let (_, of_amer) = end(amer).await;
    assert!(!store.publish_output(of_amer.id, T0 + 15).await.unwrap());
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        None
    );
}

/// An activation's update (stage 3d, piece 3d.2-A2): the refresh runs
/// stored, other versions' queued refresh runs cancelled, a variant that
/// leaves recorded with its values, and one that comes back given what was
/// kept of it only with those values (C18, C30, C31). Seven days later
/// what is kept of a variant still gone is deleted.
pub async fn an_activation_refreshes_and_keeps_a_removed_variant<S: Store>(store: &S) {
    use crate::model::VARIANT_KEPT_MS;
    use openseat_types::params::{ParamDecls, VariantName};
    use openseat_types::settings::VariantSettings;
    let w = world(store).await;
    let decls: ParamDecls = serde_json::from_value(serde_json::json!({
        "region": { "type": "string", "default": "EMEA" }
    }))
    .unwrap();
    let new_version = |n: &str| {
        let mut v = version(&w.files);
        v.plan = job_plan();
        v.params = decls.clone();
        v.number = n.parse().unwrap();
        v
    };
    let one = store.insert_version(&new_version("2")).await.unwrap();
    let two = store.insert_version(&new_version("3")).await.unwrap();
    let apac = VariantName::parse("apac").unwrap();
    let with_region = |region: &str| VariantSettings {
        params: [("region".to_owned(), serde_json::json!(region))].into(),
        ..VariantSettings::default()
    };
    let values = |region: &str| serde_json::json!({ "region": region }).as_object().cloned();
    let refresh_of = |of: &Version, region: &str| {
        let mut row = run(of, &w.ada);
        row.trigger = RunTrigger::Refresh;
        row.requested_by = None;
        row.variant = "apac".to_owned();
        row.params = values(region);
        row
    };

    // Version one with `apac`: its refresh is stored.
    let mut next = w.report.clone();
    next.active_version_id = Some(one.id);
    next.settings
        .variants
        .insert(apac.clone(), with_region("APAC"));
    next.updated_at = T0 + 1;
    let first = refresh_of(&one, "APAC");
    let done = store
        .activate_job_version_with(&next, None, std::slice::from_ref(&first))
        .await
        .unwrap();
    assert_eq!(done.refresh, vec![first.clone()]);
    assert!(done.cancelled.is_empty() && done.gone.is_empty());
    assert_eq!(store.run(first.id).await.unwrap(), Some(first.clone()));
    // The same activation again: a queued run of the variant, version and
    // values is there, so none is added.
    let again = refresh_of(&one, "APAC");
    let done = store
        .activate_job_version_with(&done.space, None, std::slice::from_ref(&again))
        .await
        .unwrap();
    assert!(done.refresh.is_empty());
    assert_eq!(store.run(again.id).await.unwrap(), None);

    // Version two: the refresh of version one, still queued, is
    // cancelled; one that goes is not.
    let mut going = refresh_of(&one, "APAC");
    store.insert_run(&going).await.unwrap();
    going.state = RunState::Running;
    let going = store.update_run(&going, RunState::Queued).await.unwrap();
    let mut next = done.space.clone();
    next.active_version_id = Some(two.id);
    next.updated_at = T0 + 2;
    let second = refresh_of(&two, "APAC");
    let done = store
        .activate_job_version_with(&next, None, std::slice::from_ref(&second))
        .await
        .unwrap();
    assert_eq!(done.cancelled, vec![first.id]);
    let cancelled = store.run(first.id).await.unwrap().unwrap();
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.reason, Some(ErrorCode::RunCancelled));
    assert_eq!(cancelled.finished_at, Some(T0 + 2));
    assert_eq!(cancelled.revision, first.revision + 1);
    assert_eq!(
        store.run(going.id).await.unwrap().unwrap().state,
        RunState::Running
    );
    assert_eq!(done.refresh, vec![second.clone()]);

    // `second` publishes.
    let mut ended = second.clone();
    ended.state = RunState::Succeeded;
    ended.finished_at = Some(T0 + 3);
    let ended = store.update_run(&ended, RunState::Queued).await.unwrap();
    let kept = output(&ended);
    store.insert_output(&kept).await.unwrap();
    assert!(store.publish_output(kept.id, T0 + 3).await.unwrap());

    // `apac` leaves: recorded with its complete values, its output kept.
    let mut without = store.space(w.report.id).await.unwrap().unwrap();
    without.settings.variants.clear();
    without.updated_at = T0 + 4;
    let done = store
        .activate_job_version_with(&without, None, &[])
        .await
        .unwrap();
    assert_eq!(done.gone, vec!["apac".to_owned()]);
    let gone = store.gone_variants(w.report.id).await.unwrap();
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].variant, "apac");
    assert_eq!(gone[0].params, serde_json::json!({ "region": "APAC" }));
    assert_eq!(gone[0].gone_at, T0 + 4);
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        Some(kept.clone())
    );
    // Not due before seven days.
    assert!(
        store
            .purge_gone_variants(T0 + 4 + VARIANT_KEPT_MS - 1)
            .await
            .unwrap()
            .is_empty()
    );

    // It comes back with the same values: its output is its own again.
    let mut back = done.space.clone();
    back.settings
        .variants
        .insert(apac.clone(), with_region("APAC"));
    back.updated_at = T0 + 5;
    let done = store
        .activate_job_version_with(&back, None, &[])
        .await
        .unwrap();
    assert_eq!(done.returned, vec!["apac".to_owned()]);
    assert!(done.purged.is_empty());
    assert!(store.gone_variants(w.report.id).await.unwrap().is_empty());
    assert_eq!(
        store
            .current_output(w.report.id, "apac")
            .await
            .unwrap()
            .map(|o| o.id),
        Some(kept.id)
    );

    // It leaves again and comes back with other values: what was kept is
    // deleted.
    let mut without = done.space.clone();
    without.settings.variants.clear();
    without.updated_at = T0 + 6;
    let done = store
        .activate_job_version_with(&without, None, &[])
        .await
        .unwrap();
    let mut other = done.space.clone();
    other
        .settings
        .variants
        .insert(apac.clone(), with_region("AMER"));
    other.updated_at = T0 + 7;
    let done = store
        .activate_job_version_with(&other, None, &[])
        .await
        .unwrap();
    assert!(done.returned.is_empty());
    assert_eq!(done.purged.len(), 1);
    assert_eq!(done.purged[0].variant, "apac");
    assert_eq!(done.purged[0].outputs, vec![kept.id]);
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        None
    );
    assert_eq!(store.output(kept.id).await.unwrap(), None);
    assert!(store.gone_variants(w.report.id).await.unwrap().is_empty());

    // An output of the new values, then it leaves for good: seven days
    // later the clean-up deletes what is kept.
    let mut amer = refresh_of(&two, "AMER");
    store.insert_run(&amer).await.unwrap();
    amer.state = RunState::Succeeded;
    let amer = store.update_run(&amer, RunState::Queued).await.unwrap();
    let of_amer = output(&amer);
    store.insert_output(&of_amer).await.unwrap();
    assert!(store.publish_output(of_amer.id, T0 + 8).await.unwrap());
    let mut without = store.space(w.report.id).await.unwrap().unwrap();
    without.settings.variants.clear();
    without.updated_at = T0 + 9;
    store
        .activate_job_version_with(&without, None, &[])
        .await
        .unwrap();
    let purged = store
        .purge_gone_variants(T0 + 9 + VARIANT_KEPT_MS)
        .await
        .unwrap();
    assert_eq!(purged.len(), 1);
    assert_eq!(purged[0].space_id, w.report.id);
    assert_eq!(purged[0].outputs, vec![of_amer.id]);
    assert_eq!(store.output(of_amer.id).await.unwrap(), None);
    assert_eq!(
        store.current_output(w.report.id, "apac").await.unwrap(),
        None
    );
    assert!(store.gone_variants(w.report.id).await.unwrap().is_empty());
    assert!(
        store
            .purge_gone_variants(T0 + 9 + 2 * VARIANT_KEPT_MS)
            .await
            .unwrap()
            .is_empty()
    );

    // A variant removed by a plain write of the settings, not an
    // activation (such as a deployment as a service): that write records
    // it, with its values then, and it is deleted seven days later.
    let mut emea = store.space(w.report.id).await.unwrap().unwrap();
    emea.settings.variants.insert(
        VariantName::parse("emea").unwrap(),
        VariantSettings::default(),
    );
    emea.updated_at = T0 + 10;
    let emea = store.update_space(&emea).await.unwrap();
    let mut rendered = run(&two, &w.ada);
    rendered.variant = "emea".to_owned();
    rendered.params = values("EMEA");
    store.insert_run(&rendered).await.unwrap();
    rendered.state = RunState::Succeeded;
    let rendered = store.update_run(&rendered, RunState::Queued).await.unwrap();
    let of_emea = output(&rendered);
    store.insert_output(&of_emea).await.unwrap();
    assert!(store.publish_output(of_emea.id, T0 + 11).await.unwrap());
    let mut plain = emea.clone();
    plain.settings.variants.clear();
    plain.updated_at = T0 + 12;
    store.update_space(&plain).await.unwrap();
    let gone = store.gone_variants(w.report.id).await.unwrap();
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].variant, "emea");
    assert_eq!(gone[0].params, serde_json::json!({ "region": "EMEA" }));
    assert_eq!(gone[0].gone_at, T0 + 12);
    assert!(store.purge_gone_variants(T0 + 13).await.unwrap().is_empty());
    let purged = store
        .purge_gone_variants(T0 + 12 + VARIANT_KEPT_MS)
        .await
        .unwrap();
    assert_eq!(purged.len(), 1);
    assert_eq!(purged[0].variant, "emea");
    assert_eq!(store.output(of_emea.id).await.unwrap(), None);
}

/// A job space activated once, with a schedule and a variant: the start
/// of the two cases below. Gives the world and the space as stored.
async fn a_job_with_a_variant<S: Store>(store: &S) -> (World, Space) {
    use openseat_types::params::{ParamDecls, VariantName};
    use openseat_types::settings::VariantSettings;
    let w = world(store).await;
    let mut declared = version(&w.files);
    declared.plan = job_plan();
    declared.params = serde_json::from_value::<ParamDecls>(serde_json::json!({
        "region": { "type": "string", "default": "EMEA" }
    }))
    .unwrap();
    let declared = store.insert_version(&declared).await.unwrap();
    let mut start = store.space(w.report.id).await.unwrap().unwrap();
    start.active_version_id = Some(declared.id);
    start.settings.job.schedule = Some("0 7 * * *".to_owned());
    start.settings.variants.insert(
        VariantName::parse("apac").unwrap(),
        VariantSettings {
            params: [("region".to_owned(), serde_json::json!("APAC"))].into(),
            ..VariantSettings::default()
        },
    );
    start.updated_at = T0 + 1;
    let read = store
        .activate_job_version_with(&start, None, &[])
        .await
        .unwrap()
        .space;
    (w, read)
}

/// An activation of `from` that changes everything an activation writes:
/// the version, the schedule, a variant that leaves, a refresh run.
fn an_activation_of(w: &World, from: &Space, at: i64) -> (Space, Run) {
    let mut next = from.clone();
    next.active_version_id = Some(w.one.id);
    next.settings.job.schedule = Some("30 9 * * *".to_owned());
    next.settings.variants.clear();
    next.updated_at = at;
    let mut refresh = run(&w.one, &w.ada);
    refresh.trigger = RunTrigger::Refresh;
    refresh.requested_by = None;
    (next, refresh)
}

/// The activation is refused as a conflict, and the space, its schedule,
/// its variants and its runs are as they were.
async fn refused_with_nothing_written<S: Store>(
    store: &S,
    next: &Space,
    refresh: &Run,
    before: &Space,
) {
    let schedule = store.schedule(before.id).await.unwrap();
    assert_eq!(
        store
            .activate_job_version_with(next, None, std::slice::from_ref(refresh))
            .await
            .map(|done| done.space),
        Err(StoreError::Conflict)
    );
    assert_eq!(store.space(before.id).await.unwrap().as_ref(), Some(before));
    assert_eq!(store.schedule(before.id).await.unwrap(), schedule);
    assert!(store.gone_variants(before.id).await.unwrap().is_empty());
    assert_eq!(store.run(refresh.id).await.unwrap(), None);
}

/// One writer, one step at a time: an activation of a space read before
/// another change of it is refused as a conflict, and writes nothing that
/// goes with it: no schedule, no record of a variant that leaves, no
/// refresh run.
pub async fn a_stale_activation_writes_nothing<S: Store>(store: &S) {
    let (w, read) = a_job_with_a_variant(store).await;
    // Another change of the settings comes first.
    let mut titled = read.clone();
    titled.title = Some("Report".to_owned());
    titled.updated_at = T0 + 2;
    let titled = store.update_space(&titled).await.unwrap();
    // The activation from the space as read before it.
    let (stale, refresh) = an_activation_of(&w, &read, T0 + 3);
    refused_with_nothing_written(store, &stale, &refresh, &titled).await;
}

/// An activation whose compare-and-set changes no row is refused as a
/// conflict and writes nothing, even when nothing it read before told it
/// so. `hold` is given the space the activation will write, and makes the
/// database change no row for it (on SQLite, a trigger that ignores that
/// update). With one writer this cannot happen by itself; with several,
/// another writer can come between the check of the revision and the
/// write.
pub async fn an_activation_that_changes_no_row_writes_nothing<S: Store>(
    store: &S,
    hold: impl AsyncFnOnce(&Space),
) {
    let (w, read) = a_job_with_a_variant(store).await;
    let (next, refresh) = an_activation_of(&w, &read, T0 + 3);
    hold(&next).await;
    refused_with_nothing_written(store, &next, &refresh, &read).await;
}

// ---------------------------------------------------------------------
// The gate of a space's runs, and writes as a run's holder (stage 5,
// piece 5.2d1).

fn node(name: &str) -> NodeId {
    NodeId(name.to_owned())
}

fn gate(concurrency: Concurrency, queue: u32) -> RunGate {
    RunGate { concurrency, queue }
}

fn room(per_space: u32, concurrency: Concurrency) -> TakeGate {
    TakeGate {
        one: false,
        per_space: Some(per_space),
        concurrency,
    }
}

/// `run`, prepared as its taker prepares it.
fn started(run: &Run, at: i64) -> Run {
    let mut next = run.clone();
    next.state = RunState::Running;
    next.updated_at = at;
    next.started_at = Some(at);
    next.instance_id = Some(InstanceId::new());
    next.time_limit = Some(60_000);
    next
}

/// A run stored `queued` and taken by `by`.
async fn taken<S: Store>(store: &S, w: &World, by: &str) -> Run {
    let row = run(&w.one, &w.ada);
    store.insert_run(&row).await.unwrap();
    let gate = TakeGate {
        one: false,
        per_space: None,
        concurrency: Concurrency::Allow,
    };
    match store
        .take_run(&started(&row, T0 + 1), &node(by), gate, false)
        .await
        .unwrap()
    {
        Taken::Yes(stored) => stored,
        other => panic!("not taken: {other:?}"),
    }
}

/// [EL5] A migration is taken only while the deployment that names it is
/// `migrating`, and only while no other migration of the space is under
/// way: none that runs, none that waits for longer, and no unit of one that
/// may still run. Another run's unit does not count.
pub async fn a_migration_is_taken_for_its_deployment_and_alone<S: Store>(store: &S) {
    let w = world(store).await;
    let any = TakeGate {
        one: false,
        per_space: None,
        concurrency: Concurrency::Allow,
    };
    let migration = || Run {
        trigger: RunTrigger::Migrate,
        ..run(&w.one, &w.ada)
    };
    let take = async |row: &Run, at| {
        let next = started(row, at);
        store.take_run(&next, &node("node-1"), any, false).await
    };
    let first = migration();
    store.insert_run(&first).await.unwrap();
    assert_eq!(
        take(&first, T0 + 1).await,
        Ok(Taken::NoRoom),
        "no deployment"
    );

    let mut of = super::deployment(&w.files, &w.ada);
    store.lock_space(&of).await.unwrap();
    store.set_deployment_run(of.id, first.id).await.unwrap();
    assert_eq!(take(&first, T0 + 1).await, Ok(Taken::NoRoom), "too early");
    let was = std::mem::replace(&mut of.state, DeploymentState::Migrating);
    of = store.update_deployment(&of, was).await.unwrap();

    // One that waits for longer goes first; a later one does not count.
    let second = migration();
    store.insert_run(&second).await.unwrap();
    assert!(first.id.to_string() < second.id.to_string());
    let Ok(Taken::Yes(going)) = take(&first, T0 + 1).await else {
        panic!("the migration of the deployment is taken");
    };

    // The deployment is over, and its migration still runs.
    of.state = DeploymentState::Failed;
    of.finished_at = Some(T0 + 2);
    store
        .update_deployment(&of, DeploymentState::Migrating)
        .await
        .unwrap();
    let mut next = super::deployment(&w.files, &w.ada);
    store.lock_space(&next).await.unwrap();
    store.set_deployment_run(next.id, second.id).await.unwrap();
    next.state = DeploymentState::Migrating;
    let next = store
        .update_deployment(&next, DeploymentState::Queued)
        .await
        .unwrap();
    assert_eq!(take(&second, T0 + 3).await, Ok(Taken::NoRoom), "it runs");

    let unit = |run_id| StrayUnit {
        run_id,
        space_id: w.report.id,
        instance_id: InstanceId::new(),
        until: T0 + 100,
    };
    store.put_stray_unit(&unit(first.id), T0).await.unwrap();
    let ended = Run {
        state: RunState::Lost,
        updated_at: T0 + 4,
        finished_at: Some(T0 + 4),
        ..going
    };
    store.update_run(&ended, RunState::Running).await.unwrap();
    assert_eq!(take(&second, T0 + 5).await, Ok(Taken::NoRoom), "its unit");

    // A unit whose run is not known counts; one of another run does not.
    store.delete_stray_unit(first.id).await.unwrap();
    let unknown = unit(RunId::new());
    store.put_stray_unit(&unknown, T0).await.unwrap();
    assert_eq!(take(&second, T0 + 5).await, Ok(Taken::NoRoom), "unknown");
    store.delete_stray_unit(unknown.run_id).await.unwrap();
    let job = finished(store, &w.one, &w.ada).await;
    store.put_stray_unit(&unit(job.id), T0).await.unwrap();

    // The deployment ends while its migration waits.
    let mut over = next.clone();
    over.state = DeploymentState::Failed;
    over.finished_at = Some(T0 + 6);
    store
        .update_deployment(&over, DeploymentState::Migrating)
        .await
        .unwrap();
    assert_eq!(take(&second, T0 + 7).await, Ok(Taken::NoRoom), "over");

    // The same for one that is not over, and with a unit whose time passed.
    let mut last = super::deployment(&w.files, &w.ada);
    store.lock_space(&last).await.unwrap();
    let third = migration();
    store.insert_run(&third).await.unwrap();
    store.set_deployment_run(last.id, third.id).await.unwrap();
    last.state = DeploymentState::Migrating;
    store
        .update_deployment(&last, DeploymentState::Queued)
        .await
        .unwrap();
    assert_eq!(take(&third, T0 + 8).await, Ok(Taken::NoRoom), "one waits");
    let cancelled = Run {
        state: RunState::Cancelled,
        updated_at: T0 + 8,
        finished_at: Some(T0 + 8),
        ..second
    };
    store
        .update_run(&cancelled, RunState::Queued)
        .await
        .unwrap();
    store.put_stray_unit(&unit(first.id), T0).await.unwrap();
    assert_eq!(take(&third, T0 + 99).await, Ok(Taken::NoRoom), "its unit");
    assert!(matches!(take(&third, T0 + 100).await, Ok(Taken::Yes(_))));
}

/// [EL5] That the migration of a version succeeded is read from its run,
/// from a deployment that succeeded with it, or from the space that has it
/// active, so it holds when one of them was removed.
pub async fn a_version_has_migrated_when_a_row_says_so<S: Store>(store: &S) {
    let w = world(store).await;
    let one = w.one.id;
    let migrated = async || store.migration_succeeded(one).await.unwrap();
    assert!(!migrated().await, "nothing names the version");
    // The runs of another trigger say nothing.
    finished(store, &w.one, &w.ada).await;
    assert!(!migrated().await);

    let migration = Run {
        trigger: RunTrigger::Migrate,
        ..run(&w.one, &w.ada)
    };
    store.insert_run(&migration).await.unwrap();
    assert!(!migrated().await, "it waits");
    for (state, says) in [(RunState::Failed, false), (RunState::Succeeded, true)] {
        let migration = Run {
            id: RunId::new(),
            state,
            finished_at: Some(T0 + 1),
            ..migration.clone()
        };
        store.insert_run(&migration).await.unwrap();
        assert_eq!(migrated().await, says, "{state:?}");
        assert!(!store.migration_succeeded(VersionId::new()).await.unwrap());
    }

    // The run is pruned only once the version does not need it to show that:
    // a version stored before its migration ran has nothing else.
    let mut early = version(&w.files);
    early.definition_version = String::new();
    let early = store.insert_version(&early).await.unwrap();
    let mut of_early = Run {
        id: RunId::new(),
        version_id: early.id,
        version_number: early.number,
        state: RunState::Succeeded,
        finished_at: Some(T0 + 1),
        ..migration.clone()
    };
    store.insert_run(&of_early).await.unwrap();
    of_early.id = RunId::new();
    of_early.state = RunState::Failed;
    store.insert_run(&of_early).await.unwrap();
    store.prune_runs(w.report.id, 0, T0 + 9).await.unwrap();
    let left = store.list_runs(w.report.id, None, 50).await.unwrap();
    let ended: Vec<_> = left.iter().filter(|r| r.finished_at.is_some()).collect();
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0].state, RunState::Succeeded);
    assert!(store.migration_succeeded(early.id).await.unwrap());
    store.delete_version(early.id, T0 + 10).await.unwrap();
    let pruned = store.prune_runs(w.report.id, 0, T0 + 11).await.unwrap();
    assert_eq!(pruned, [ended[0].id], "its version is gone");

    // The deployment of another version.
    let two = store.insert_version(&version(&w.files)).await.unwrap();
    let other = two.id;
    let mut of = super::deployment(&w.files, &w.ada);
    of.version_id = Some(other);
    store.lock_space(&of).await.unwrap();
    assert!(!store.migration_succeeded(other).await.unwrap(), "not over");
    of.state = DeploymentState::Succeeded;
    of.finished_at = Some(T0 + 2);
    store
        .update_deployment(&of, DeploymentState::Queued)
        .await
        .unwrap();
    assert!(store.migration_succeeded(other).await.unwrap());
}

/// [5.2d1] A request passes the gate in the store: `skip` refuses while
/// a run of the same variant is not over and names it; a full queue is
/// refused with the number waiting; `queue` and `allow` admit. Nothing
/// is stored with a refusal.
pub async fn a_request_passes_the_gate<S: Store>(store: &S) {
    let w = world(store).await;
    let first = run(&w.one, &w.ada);
    assert_eq!(
        store
            .request_run(&first, gate(Concurrency::Skip, 3))
            .await
            .unwrap(),
        Admitted::Yes
    );
    assert_eq!(store.run(first.id).await.unwrap(), Some(first.clone()));
    // The same request again, as after a lost answer, is the same run.
    assert_eq!(
        store
            .request_run(&first, gate(Concurrency::Skip, 3))
            .await
            .unwrap(),
        Admitted::Yes
    );
    // `skip`: a second run of the same variant is refused, by the id of
    // the one that is not over; another variant is admitted.
    let second = run(&w.one, &w.ada);
    assert_eq!(
        store
            .request_run(&second, gate(Concurrency::Skip, 3))
            .await
            .unwrap(),
        Admitted::AlreadyActive(first.id, RunState::Queued)
    );
    assert_eq!(store.run(second.id).await.unwrap(), None);
    let mut of_emea = run(&w.one, &w.ada);
    of_emea.variant = "emea".to_owned();
    assert_eq!(
        store
            .request_run(&of_emea, gate(Concurrency::Skip, 3))
            .await
            .unwrap(),
        Admitted::Yes
    );
    // A running run refuses as a waiting one does.
    let going = match store
        .take_run(
            &started(&first, T0 + 1),
            &node("node-1"),
            room(2, Concurrency::Skip),
            false,
        )
        .await
        .unwrap()
    {
        Taken::Yes(stored) => stored,
        other => panic!("not taken: {other:?}"),
    };
    assert_eq!(
        store
            .request_run(&second, gate(Concurrency::Skip, 3))
            .await
            .unwrap(),
        Admitted::AlreadyActive(first.id, RunState::Running)
    );
    // `queue` and `allow` admit beside it, up to the queue's length:
    // one waits already (the variant's), so two more fit in three.
    for concurrency in [Concurrency::Queue, Concurrency::Allow] {
        let next = run(&w.one, &w.ada);
        assert_eq!(
            store
                .request_run(&next, gate(concurrency, 3))
                .await
                .unwrap(),
            Admitted::Yes
        );
    }
    let late = run(&w.one, &w.ada);
    for concurrency in [Concurrency::Queue, Concurrency::Allow] {
        assert_eq!(
            store
                .request_run(&late, gate(concurrency, 3))
                .await
                .unwrap(),
            Admitted::QueueFull(3)
        );
    }
    assert_eq!(store.run(late.id).await.unwrap(), None);
    // A run that is over counts no more.
    let mut over = going.clone();
    over.state = RunState::Succeeded;
    over.finished_at = Some(T0 + 9);
    store.update_run(&over, RunState::Running).await.unwrap();
    assert_eq!(
        store
            .request_run(&late, gate(Concurrency::Queue, 4))
            .await
            .unwrap(),
        Admitted::Yes
    );
}

/// [C141(1)] A run is taken with no deadline, and its holder records that
/// one is armed: only the member the row names, and only while it is
/// `running`. The write changes nothing else of the row, its revision
/// included, so that the task that carries the run goes on writing it.
pub async fn a_run_s_deadline_is_recorded_by_its_holder_only<S: Store>(store: &S) {
    let w = world(store).await;
    let stored = taken(store, &w, "node-1").await;
    assert!(!stored.has_deadline, "taken with no deadline armed");
    // Another member does not record it.
    assert!(
        !store
            .set_run_deadline(stored.id, &node("node-2"), true)
            .await
            .unwrap()
    );
    assert!(!store.run(stored.id).await.unwrap().unwrap().has_deadline);
    // The holder does, and nothing but the flag changes.
    assert!(
        store
            .set_run_deadline(stored.id, &node("node-1"), true)
            .await
            .unwrap()
    );
    let after = store.run(stored.id).await.unwrap().unwrap();
    assert!(after.has_deadline);
    assert_eq!(
        Run {
            has_deadline: false,
            hook_id: None,
            ..after.clone()
        },
        stored
    );
    // Again: the same answer, the same row.
    assert!(
        store
            .set_run_deadline(stored.id, &node("node-1"), true)
            .await
            .unwrap()
    );
    assert_eq!(store.run(stored.id).await.unwrap().unwrap(), after);
    // A holder whose backend can no longer arm takes it back; another
    // member cannot.
    assert!(
        !store
            .set_run_deadline(stored.id, &node("node-2"), false)
            .await
            .unwrap()
    );
    assert!(store.run(stored.id).await.unwrap().unwrap().has_deadline);
    assert!(
        store
            .set_run_deadline(stored.id, &node("node-1"), false)
            .await
            .unwrap()
    );
    assert_eq!(store.run(stored.id).await.unwrap().unwrap(), stored);
    assert!(
        store
            .set_run_deadline(stored.id, &node("node-1"), true)
            .await
            .unwrap()
    );
    // The run's task writes it by the revision it knows, and keeps the flag.
    let mut ended = stored.clone();
    ended.state = RunState::Succeeded;
    ended.finished_at = Some(T0 + 9);
    let written = store
        .update_run_as(&ended, RunState::Running, &node("node-1"))
        .await
        .unwrap();
    assert!(written.has_deadline);
    // A run that is over, or one that is not there, has none recorded.
    assert!(
        !store
            .set_run_deadline(stored.id, &node("node-1"), true)
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_run_deadline(RunId::new(), &node("node-1"), true)
            .await
            .unwrap()
    );
}

/// [5.2d1] A waiting run is taken once, by one member: the row then
/// names the taker and says whether it has a deadline. No room at the
/// space's limit or, unless runs overlap, beside a run of the same
/// variant; a run that was cancelled or taken is not taken.
pub async fn a_waiting_run_is_taken_once<S: Store>(store: &S) {
    let w = world(store).await;
    let first = run(&w.one, &w.ada);
    let second = run(&w.one, &w.ada);
    let third = run(&w.one, &w.ada);
    for row in [&first, &second, &third] {
        store.insert_run(row).await.unwrap();
    }
    let prepared = started(&first, T0 + 3);
    let stored = match store
        .take_run(
            &prepared,
            &node("node-2"),
            room(2, Concurrency::Allow),
            true,
        )
        .await
        .unwrap()
    {
        Taken::Yes(stored) => stored,
        other => panic!("not taken: {other:?}"),
    };
    assert_eq!(stored, store.run(first.id).await.unwrap().unwrap());
    assert_eq!(stored.state, RunState::Running);
    // The row was written with the requester's id; it names the taker.
    assert_eq!(
        (first.node_id.as_str(), stored.node_id.as_str()),
        ("node-1", "node-2")
    );
    assert!(stored.has_deadline);
    assert_eq!(stored.revision, first.revision + 1);
    assert_eq!(
        (stored.started_at, &stored.instance_id, stored.time_limit),
        (
            prepared.started_at,
            &prepared.instance_id,
            prepared.time_limit
        )
    );
    // Taken already: a second take of the same run writes nothing.
    assert_eq!(
        store
            .take_run(
                &prepared,
                &node("node-1"),
                room(2, Concurrency::Allow),
                false
            )
            .await
            .unwrap(),
        Taken::NotQueued
    );
    assert_eq!(store.run(first.id).await.unwrap().unwrap(), stored);
    // The same take by the same member, sent again after its answer was
    // lost, is the take that was made (C129(3)): the stored row, and
    // nothing written, although the run fills the space's one place.
    assert_eq!(
        store
            .take_run(
                &prepared,
                &node("node-2"),
                room(1, Concurrency::Queue),
                true
            )
            .await
            .unwrap(),
        Taken::Yes(stored.clone())
    );
    assert_eq!(store.run(first.id).await.unwrap().unwrap(), stored);
    // Another start of the run by that member is not that take.
    assert_eq!(
        store
            .take_run(
                &started(&first, T0 + 3),
                &node("node-2"),
                room(2, Concurrency::Allow),
                true
            )
            .await
            .unwrap(),
        Taken::NotQueued
    );
    // `queue` and `skip`: no room beside a run of the same variant;
    // another variant has room.
    for concurrency in [Concurrency::Queue, Concurrency::Skip] {
        assert_eq!(
            store
                .take_run(
                    &started(&second, T0 + 4),
                    &node("node-1"),
                    room(2, concurrency),
                    false
                )
                .await
                .unwrap(),
            Taken::NoRoom
        );
    }
    assert_eq!(
        store.run(second.id).await.unwrap().unwrap().state,
        RunState::Queued
    );
    let mut of_emea = run(&w.one, &w.ada);
    of_emea.variant = "emea".to_owned();
    store.insert_run(&of_emea).await.unwrap();
    assert!(matches!(
        store
            .take_run(&started(&of_emea, T0 + 4), &node("node-1"), room(2, Concurrency::Queue), false)
            .await
            .unwrap(),
        Taken::Yes(row) if row.node_id == "node-1" && !row.has_deadline
    ));
    // The space's limit holds whatever the concurrency: two are going.
    assert_eq!(
        store
            .take_run(
                &started(&second, T0 + 5),
                &node("node-1"),
                room(2, Concurrency::Allow),
                false
            )
            .await
            .unwrap(),
        Taken::NoRoom
    );
    // A run that no limit of its space holds, as a deployment's.
    let free = TakeGate {
        one: false,
        per_space: None,
        concurrency: Concurrency::Allow,
    };
    assert!(matches!(
        store
            .take_run(&started(&second, T0 + 5), &node("node-1"), free, false)
            .await
            .unwrap(),
        Taken::Yes(_)
    ));
    // A run cancelled while it waited is not taken, nor one that never
    // was stored.
    let mut cancelled = third.clone();
    cancelled.state = RunState::Cancelled;
    cancelled.reason = Some(ErrorCode::RunCancelled);
    let cancelled = store
        .update_run(&cancelled, RunState::Queued)
        .await
        .unwrap();
    assert_eq!(
        store
            .take_run(&started(&third, T0 + 6), &node("node-1"), free, false)
            .await
            .unwrap(),
        Taken::NotQueued
    );
    assert_eq!(store.run(third.id).await.unwrap().unwrap(), cancelled);
    assert_eq!(
        store
            .take_run(
                &started(&run(&w.one, &w.ada), T0 + 6),
                &node("node-1"),
                free,
                false
            )
            .await
            .unwrap(),
        Taken::NotQueued
    );
}

/// [5.2d1] The end of a run, its mail rows and its retry are written
/// only by the member its row names (C83).
pub async fn a_run_is_ended_by_its_holder_only<S: Store>(store: &S) {
    let w = world(store).await;
    let settings = super::mail::settings(w.report.id, w.ada.id, &[], &["owner"]);
    store.put_mail_settings(&settings, 0).await.unwrap();
    let going = taken(store, &w, "node-1").await;
    let mut failed = going.clone();
    failed.state = RunState::Failed;
    failed.reason = Some(ErrorCode::RunFailed);
    failed.updated_at = T0 + 7;
    failed.finished_at = Some(T0 + 7);
    let mut retry = run(&w.one, &w.ada);
    retry.retry_of = Some(going.id);
    retry.attempt = 2;
    let unit = StrayUnit {
        run_id: going.id,
        space_id: w.report.id,
        instance_id: InstanceId::new(),
        until: T0 + 100,
    };
    let units = async || store.stray_units(w.report.id, T0 + 8).await.unwrap();
    let with_retry = EndWrites {
        unit: Some(unit.clone()),
        mail: Some(MailKind::Failure),
        retry: Some(retry.clone()),
        notify: None,
    };
    // Another member: nothing is written, neither end nor retry nor mail.
    assert_eq!(
        store
            .end_run_as(&failed, &with_retry, &node("node-2"), None)
            .await
            .unwrap(),
        Ended::NotMine
    );
    assert_eq!(store.run(going.id).await.unwrap().unwrap(), going);
    assert_eq!(store.run(retry.id).await.unwrap(), None);
    assert!(store.mail_of_run(going.id).await.unwrap().is_empty());
    assert!(units().await.is_empty(), "no unit is recorded");
    // A stale revision is a conflict, as for any end.
    let mut stale = failed.clone();
    stale.revision += 1;
    assert_eq!(
        store
            .end_run_as(&stale, &with_retry, &node("node-1"), None)
            .await
            .unwrap_err(),
        StoreError::Conflict
    );
    assert!(units().await.is_empty(), "no unit is recorded");
    // The holder: the end, the retry and the unit in one update.
    let ended = match store
        .end_run_as(&failed, &with_retry, &node("node-1"), None)
        .await
        .unwrap()
    {
        Ended::Yes(ended) => ended,
        Ended::NotMine => panic!("the holder's end was refused"),
    };
    assert_eq!(ended.run.state, RunState::Failed);
    assert_eq!(ended.retry, Some(retry.clone()));
    assert_eq!(store.run(retry.id).await.unwrap(), Some(retry));
    assert_eq!(units().await, [unit]);
    // A run that is over is not ended again: a conflict for its holder,
    // and not the other member's either.
    assert_eq!(
        store
            .end_run_as(&failed, &with_retry, &node("node-1"), None)
            .await
            .unwrap_err(),
        StoreError::Conflict
    );
    assert_eq!(
        store
            .end_run_as(&failed, &with_retry, &node("node-2"), None)
            .await
            .unwrap(),
        Ended::NotMine
    );
    // Without a retry, the holder's end writes the mail rows.
    let other = taken(store, &w, "node-2").await;
    let mut failed = other.clone();
    failed.state = RunState::Failed;
    failed.reason = Some(ErrorCode::RunFailed);
    failed.finished_at = Some(T0 + 8);
    let mailing = EndWrites {
        unit: None,
        mail: Some(MailKind::Failure),
        retry: None,
        notify: None,
    };
    assert_eq!(
        store
            .end_run_as(&failed, &mailing, &node("node-1"), None)
            .await
            .unwrap(),
        Ended::NotMine
    );
    assert!(store.mail_of_run(other.id).await.unwrap().is_empty());
    assert!(matches!(
        store
            .end_run_as(&failed, &mailing, &node("node-2"), None)
            .await
            .unwrap(),
        Ended::Yes(_)
    ));
    assert_eq!(store.mail_of_run(other.id).await.unwrap().len(), 1);
    // No run at all.
    assert_eq!(
        store
            .end_run_as(&run(&w.one, &w.ada), &mailing, &node("node-1"), None)
            .await
            .unwrap_err(),
        StoreError::NotFound
    );
}

/// [5.2d1b, C129(4)] A run that is going is changed "as" a member only
/// while its row names that member: the write of a task that lost the
/// run changes nothing.
pub async fn a_run_is_changed_by_its_holder_only<S: Store>(store: &S) {
    let w = world(store).await;
    let going = taken(store, &w, "node-1").await;
    let mut back = going.clone();
    back.state = RunState::Queued;
    back.updated_at = T0 + 2;
    back.started_at = None;
    back.instance_id = None;
    back.time_limit = None;
    assert_eq!(
        store
            .update_run_as(&back, RunState::Running, &node("node-2"))
            .await
            .unwrap_err(),
        StoreError::Conflict
    );
    assert_eq!(store.run(going.id).await.unwrap().unwrap(), going);
    let waits = store
        .update_run_as(&back, RunState::Running, &node("node-1"))
        .await
        .unwrap();
    assert_eq!(waits.state, RunState::Queued);
    assert_eq!(waits.revision, going.revision + 1);
    assert_eq!(store.run(going.id).await.unwrap().unwrap(), waits);
    // A row that changed is a conflict, as for `update_run`, and a run
    // that is not stored is not found.
    assert_eq!(
        store
            .update_run_as(&back, RunState::Running, &node("node-1"))
            .await
            .unwrap_err(),
        StoreError::Conflict
    );
    assert_eq!(
        store
            .update_run_as(&run(&w.one, &w.ada), RunState::Running, &node("node-1"))
            .await
            .unwrap_err(),
        StoreError::NotFound
    );
}

/// [5.2d1b, C90, C129(2)] A run is not moved from a member that lives,
/// whoever asks: the store refuses it, and the caller's reading of the
/// members is not what the rule rests on. Once the member is ended the
/// run is moved.
pub async fn a_living_member_s_run_is_not_moved<S: Store>(store: &S) {
    let w = world(store).await;
    let alive = super::members::joined(store, "alpha").await;
    // Only an active member takes a run (piece 5.2e1).
    store.activate_member(&alive.id).await.unwrap();
    let going = taken(store, &w, alive.id.as_str()).await;
    assert!(
        !store
            .move_run(going.id, &alive.id, &node("node-2"))
            .await
            .unwrap(),
        "a member that lives keeps its run"
    );
    store.activate_member(&alive.id).await.unwrap();
    assert!(
        !store
            .move_run(going.id, &alive.id, &node("node-2"))
            .await
            .unwrap(),
        "a member that is active keeps its run"
    );
    assert_eq!(store.run(going.id).await.unwrap().unwrap(), going);
    // Nor one that drains: it is not ended (C129(2)).
    if !store.drain_member(&alive.id, None).await.unwrap() {
        // The last active member is not drained: another one works.
        let other = super::members::joined(store, "beta").await;
        super::members::confirmed(store).await;
        assert!(store.witness_member(&other.id, &alive.id).await.unwrap());
        store.activate_member(&other.id).await.unwrap();
        assert!(store.drain_member(&alive.id, None).await.unwrap());
    }
    assert!(
        !store
            .move_run(going.id, &alive.id, &node("node-2"))
            .await
            .unwrap(),
        "a member that drains keeps its run"
    );
    assert_eq!(store.run(going.id).await.unwrap().unwrap(), going);
    assert!(store.leave_member(&alive.id, true).await.unwrap());
    assert!(
        store
            .move_run(going.id, &alive.id, &node("node-2"))
            .await
            .unwrap()
    );
    assert_eq!(
        store.run(going.id).await.unwrap().unwrap().node_id,
        "node-2"
    );
}

/// [6.3-A, C32, C75 (5)] A run passes between members with its pod's
/// row: the move of the run gives the open row of its unit that names the
/// member it moves from to the member it moves to, in the same step, with
/// the epoch it had (the new holder takes it above that at its first use).
/// A row that names another member, or is closed, is left as it is, and a
/// move that is refused moves no row.
pub async fn a_moved_run_takes_its_pods_row<S: Store>(store: &S) {
    use crate::model::{RemoteChange, RemoteKind};
    let w = world(store).await;
    let pod_of = |run: &Run, member: &str| {
        let mut row = super::remote::instance(member, 6);
        row.id = run.instance_id.clone().expect("a running run has its unit");
        row.kind = RemoteKind::Run;
        row.run_id = Some(run.id);
        row
    };
    let holder = async |run: &Run| {
        let id = run.instance_id.clone().unwrap();
        let row = store.remote_instance(&id).await.unwrap().unwrap();
        (row.member_id, row.owner_epoch)
    };
    let going = taken(store, &w, "node-1").await;
    assert!(
        store
            .insert_remote_instance(&pod_of(&going, "node-1"))
            .await
            .unwrap()
    );
    // Refused (from a member the run does not name): no row moves.
    assert!(
        !store
            .move_run(going.id, &node("node-3"), &node("node-2"))
            .await
            .unwrap()
    );
    assert_eq!(holder(&going).await, ("node-1".to_owned(), 6));
    assert!(
        store
            .move_run(going.id, &node("node-1"), &node("node-2"))
            .await
            .unwrap()
    );
    assert_eq!(holder(&going).await, ("node-2".to_owned(), 6));
    // A row of another member stays.
    let other = taken(store, &w, "node-1").await;
    assert!(
        store
            .insert_remote_instance(&pod_of(&other, "node-9"))
            .await
            .unwrap()
    );
    assert!(
        store
            .move_run(other.id, &node("node-1"), &node("node-2"))
            .await
            .unwrap()
    );
    assert_eq!(holder(&other).await, ("node-9".to_owned(), 6));
    // A closed row stays.
    let ended = taken(store, &w, "node-1").await;
    let closed = pod_of(&ended, "node-1");
    assert!(store.insert_remote_instance(&closed).await.unwrap());
    let close = RemoteChange::Closed {
        reason: "stopped".to_owned(),
        detail: None,
        at: T0 + 2,
        exit_code: None,
        exit_reason: None,
    };
    assert!(
        store
            .change_remote_instance(&closed.id, "node-1", 6, &close)
            .await
            .unwrap()
    );
    assert!(
        store
            .move_run(ended.id, &node("node-1"), &node("node-2"))
            .await
            .unwrap()
    );
    assert_eq!(holder(&ended).await, ("node-1".to_owned(), 6));
    // To a member: under that member's node name, so that a later member
    // of its node takes it should this one go before it took it.
    let to = super::members::joined(store, "gamma").await;
    let third = taken(store, &w, "node-1").await;
    assert!(
        store
            .insert_remote_instance(&pod_of(&third, "node-1"))
            .await
            .unwrap()
    );
    assert!(
        store
            .move_run(third.id, &node("node-1"), &to.id)
            .await
            .unwrap()
    );
    let row = store
        .remote_instance(third.instance_id.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.member_id.as_str(), row.owner_name.as_str()),
        (to.id.as_str(), "gamma")
    );
}

/// [5.2d1] An output is recorded and made current only by the member
/// its run's row names, and only while the run is `running` (C83,
/// C124(4)); a run moves once, from the member its row names.
pub async fn an_output_is_written_by_its_runs_holder_only<S: Store>(store: &S) {
    let w = world(store).await;
    let mut active = w.report.clone();
    active.active_version_id = Some(w.one.id);
    active.updated_at = T0 + 1;
    store.activate_job_version(&active, None).await.unwrap();

    let going = taken(store, &w, "node-1").await;
    let made = output(&going);
    // Another member records nothing.
    assert!(
        !store
            .insert_output_as(&made, &node("node-2"))
            .await
            .unwrap()
    );
    assert_eq!(store.output(made.id).await.unwrap(), None);
    // The holder records it, and a repeat is fine.
    assert!(
        store
            .insert_output_as(&made, &node("node-1"))
            .await
            .unwrap()
    );
    assert!(
        store
            .insert_output_as(&made, &node("node-1"))
            .await
            .unwrap()
    );
    assert_eq!(store.output(made.id).await.unwrap(), Some(made.clone()));
    // Another member publishes nothing.
    assert!(
        !store
            .publish_output_as(made.id, &node("node-2"), T0 + 5)
            .await
            .unwrap()
    );
    assert_eq!(store.current_output(w.report.id, "").await.unwrap(), None);
    // The run moves to another member, once, from the one its row names.
    assert!(
        !store
            .move_run(going.id, &node("node-3"), &node("node-2"))
            .await
            .unwrap()
    );
    assert!(
        store
            .move_run(going.id, &node("node-1"), &node("node-2"))
            .await
            .unwrap()
    );
    assert!(
        !store
            .move_run(going.id, &node("node-1"), &node("node-2"))
            .await
            .unwrap()
    );
    let moved = store.run(going.id).await.unwrap().unwrap();
    assert_eq!(moved.node_id, "node-2");
    assert_eq!(moved.revision, going.revision + 1);
    assert_eq!(moved.state, RunState::Running);
    // The member it left publishes nothing and records nothing more.
    assert!(
        !store
            .publish_output_as(made.id, &node("node-1"), T0 + 6)
            .await
            .unwrap()
    );
    let mut second = output(&going);
    second.id = OutputId::new();
    assert!(
        !store
            .insert_output_as(&second, &node("node-1"))
            .await
            .unwrap()
    );
    assert_eq!(store.current_output(w.report.id, "").await.unwrap(), None);
    // Its holder does.
    assert!(
        store
            .publish_output_as(made.id, &node("node-2"), T0 + 7)
            .await
            .unwrap()
    );
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(made.clone())
    );
    // A run that is over is not moved, and nothing is written as its
    // holder any more.
    let mut over = moved.clone();
    over.state = RunState::Succeeded;
    over.finished_at = Some(T0 + 9);
    store.update_run(&over, RunState::Running).await.unwrap();
    assert!(
        !store
            .move_run(going.id, &node("node-2"), &node("node-1"))
            .await
            .unwrap()
    );
    assert!(
        !store
            .insert_output_as(&second, &node("node-2"))
            .await
            .unwrap()
    );
    let late = taken(store, &w, "node-2").await;
    let newer = output(&late);
    assert!(
        store
            .insert_output_as(&newer, &node("node-2"))
            .await
            .unwrap()
    );
    let mut over = late.clone();
    over.state = RunState::Lost;
    over.finished_at = Some(T0 + 10);
    store.update_run(&over, RunState::Running).await.unwrap();
    assert!(
        !store
            .publish_output_as(newer.id, &node("node-2"), T0 + 11)
            .await
            .unwrap(),
        "a run that was lost publishes nothing"
    );
    assert_eq!(
        store.current_output(w.report.id, "").await.unwrap(),
        Some(made)
    );
    // An output that is not stored.
    assert_eq!(
        store
            .publish_output_as(OutputId::new(), &node("node-2"), T0 + 12)
            .await
            .unwrap_err(),
        StoreError::NotFound
    );
}

/// [5.2d1, C102] A space that one member holds has its runs taken by
/// that member only: another is told who holds it, and nothing is
/// written. `hold` writes the holder into the space's placement row,
/// which piece 5.2c3 does through the store.
pub async fn a_held_space_s_run_is_taken_by_its_holder<S: Store>(
    store: &S,
    hold: impl AsyncFnOnce(openseat_types::id::SpaceId, &str),
) {
    let w = world(store).await;
    let waiting = run(&w.one, &w.ada);
    store.insert_run(&waiting).await.unwrap();
    hold(w.report.id, "node-2").await;
    assert_eq!(
        store
            .take_run(
                &started(&waiting, T0 + 1),
                &node("node-1"),
                room(2, Concurrency::Allow),
                false
            )
            .await
            .unwrap(),
        Taken::HeldBy(node("node-2"))
    );
    assert_eq!(store.run(waiting.id).await.unwrap(), Some(waiting.clone()));
    assert!(matches!(
        store
            .take_run(
                &started(&waiting, T0 + 1),
                &node("node-2"),
                room(2, Concurrency::Allow),
                false
            )
            .await
            .unwrap(),
        Taken::Yes(row) if row.node_id == "node-2"
    ));
    // The placement row goes with its space.
    let stored = store.space(w.report.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(w.report.id, stored.revision)
        .await
        .unwrap();
}

/// [C75, C102] The first take of a run of a space kept on one member
/// writes the taker as its holder; the runs of the space are then taken
/// by that member only, whatever the other's gate says.
pub async fn the_first_take_of_a_space_kept_on_one_member_makes_its_holder<S: Store>(store: &S) {
    use super::members::{confirmed, joined};
    let w = world(store).await;
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    store.activate_member(&beta.id).await.unwrap();
    let kept = TakeGate {
        one: true,
        ..room(3, Concurrency::Allow)
    };
    let first = run(&w.one, &w.ada);
    let second = run(&w.one, &w.ada);
    store.insert_run(&first).await.unwrap();
    store.insert_run(&second).await.unwrap();
    assert_eq!(store.holder_of(w.report.id).await.unwrap(), None);
    // A take that is not of a space kept on one member makes no holder.
    assert!(matches!(
        store
            .take_run(
                &started(&first, T0 + 1),
                &alpha.id,
                room(3, Concurrency::Allow),
                false
            )
            .await
            .unwrap(),
        Taken::Yes(_)
    ));
    assert_eq!(store.holder_of(w.report.id).await.unwrap(), None);
    let third = run(&w.one, &w.ada);
    store.insert_run(&third).await.unwrap();
    // The first take of a kept space does.
    assert!(matches!(
        store
            .take_run(&started(&second, T0 + 2), &beta.id, kept, false)
            .await
            .unwrap(),
        Taken::Yes(row) if row.node_id == beta.id.as_str()
    ));
    assert_eq!(
        store.holder_of(w.report.id).await.unwrap(),
        Some(beta.id.clone())
    );
    for gate in [kept, room(3, Concurrency::Allow)] {
        assert_eq!(
            store
                .take_run(&started(&third, T0 + 3), &alpha.id, gate, false)
                .await
                .unwrap(),
            Taken::HeldBy(beta.id.clone())
        );
    }
    assert_eq!(store.run(third.id).await.unwrap(), Some(third.clone()));
    assert!(matches!(
        store
            .take_run(&started(&third, T0 + 3), &beta.id, kept, false)
            .await
            .unwrap(),
        Taken::Yes(_)
    ));
}

/// [C158(3)] A member that is draining takes no run of a space kept on one
/// member that has no holder: the run waits, and the member is not named
/// holder; a member that may hold takes it.
pub async fn a_draining_member_takes_no_run_of_a_space_without_a_holder<S: Store>(store: &S) {
    use super::members::{confirmed, joined};
    let w = world(store).await;
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    store.activate_member(&beta.id).await.unwrap();
    assert!(store.drain_member(&beta.id, None).await.unwrap());
    let kept = TakeGate {
        one: true,
        ..room(3, Concurrency::Allow)
    };
    let waiting = run(&w.one, &w.ada);
    store.insert_run(&waiting).await.unwrap();
    assert_eq!(
        store
            .take_run(&started(&waiting, T0 + 1), &beta.id, kept, false)
            .await
            .unwrap(),
        Taken::NoRoom
    );
    assert_eq!(store.holder_of(w.report.id).await.unwrap(), None);
    assert_eq!(store.run(waiting.id).await.unwrap(), Some(waiting.clone()));
    assert!(matches!(
        store
            .take_run(&started(&waiting, T0 + 2), &alpha.id, kept, false)
            .await
            .unwrap(),
        Taken::Yes(row) if row.node_id == alpha.id.as_str()
    ));
    assert_eq!(
        store.holder_of(w.report.id).await.unwrap(),
        Some(alpha.id.clone())
    );
}

/// [C159] A lone member always has its own row, so that the run of a space
/// kept on one member is taken by it, and it becomes the holder.
pub async fn a_lone_member_takes_the_run_of_a_one_node_space<S: Store>(store: &S) {
    use super::members::joined;
    let w = world(store).await;
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let kept = TakeGate {
        one: true,
        ..room(3, Concurrency::Allow)
    };
    let waiting = run(&w.one, &w.ada);
    store.insert_run(&waiting).await.unwrap();
    assert!(matches!(
        store
            .take_run(&started(&waiting, T0 + 1), &alpha.id, kept, false)
            .await
            .unwrap(),
        Taken::Yes(row) if row.node_id == alpha.id.as_str()
    ));
    assert_eq!(
        store.holder_of(w.report.id).await.unwrap(),
        Some(alpha.id.clone())
    );
}

/// [5.2e1, M1] A draining member takes no lease and no run, whatever it
/// knows of itself: the store refuses in the transaction. A renewal never
/// takes a free lease, and a member that holds one gives it up by name
/// and holder.
pub async fn a_draining_member_takes_neither_a_run_nor_a_lease<S: Store>(store: &S) {
    use crate::model::{Leased, MemberActivated};
    let w = world(store).await;
    let alpha = super::members::joined(store, "alpha").await;
    assert_eq!(
        store.activate_member(&alpha.id).await.unwrap(),
        MemberActivated::Yes
    );
    // The member that drains is not the last that is active.
    let beta = super::members::joined(store, "beta").await;
    super::members::confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Yes
    );
    let ttl = std::time::Duration::from_secs(60);
    // A renewal takes nothing that is free.
    assert_eq!(
        store.renew_lease("janitor", &alpha.id, ttl).await.unwrap(),
        None
    );
    let Leased::Held(held) = store.hold_lease("janitor", &alpha.id, ttl).await.unwrap() else {
        panic!("an active member takes a free lease");
    };
    let renewed = store
        .renew_lease("janitor", &alpha.id, ttl)
        .await
        .unwrap()
        .expect("the holder renews");
    assert_eq!(renewed.fencing, held.fencing);
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    // It renews nothing, not even what it holds; it takes no other.
    assert_eq!(
        store.renew_lease("janitor", &alpha.id, ttl).await.unwrap(),
        None
    );
    assert!(matches!(
        store.hold_lease("retention", &alpha.id, ttl).await.unwrap(),
        Leased::NotAMember
    ));
    assert_eq!(
        store
            .renew_lease("retention", &alpha.id, ttl)
            .await
            .unwrap(),
        None
    );
    // It gives the lease up by name and holder, and a second drop finds
    // nothing.
    assert!(store.drop_lease_of("janitor", &alpha.id).await.unwrap());
    assert!(!store.drop_lease_of("janitor", &alpha.id).await.unwrap());
    assert_eq!(
        store.renew_lease("janitor", &alpha.id, ttl).await.unwrap(),
        None
    );
    assert!(matches!(
        store.hold_lease("janitor", &alpha.id, ttl).await.unwrap(),
        Leased::NotAMember
    ));
    // No run is taken.
    let row = run(&w.one, &w.ada);
    store.insert_run(&row).await.unwrap();
    let gate = TakeGate {
        one: false,
        per_space: None,
        concurrency: Concurrency::Allow,
    };
    assert!(matches!(
        store
            .take_run(&started(&row, T0 + 1), &alpha.id, gate, false)
            .await
            .unwrap(),
        Taken::NoRoom
    ));
}

/// [5.2e1, L-b] The holder of a one-node space is freed only while its
/// member drains, and not while a run of the space goes on that member.
pub async fn a_drained_holder_is_not_freed_while_its_run_goes<S: Store>(store: &S) {
    use super::members::{confirmed, joined};
    let w = world(store).await;
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    store.activate_member(&beta.id).await.unwrap();
    let kept = TakeGate {
        one: true,
        ..room(3, Concurrency::Allow)
    };
    let row = run(&w.one, &w.ada);
    store.insert_run(&row).await.unwrap();
    let Taken::Yes(going) = store
        .take_run(&started(&row, T0 + 1), &alpha.id, kept, false)
        .await
        .unwrap()
    else {
        panic!("an active member takes the run");
    };
    let space = w.report.id;
    assert_eq!(
        store.holder_of(space).await.unwrap(),
        Some(alpha.id.clone())
    );
    // A member that does not drain gives up no place.
    assert!(!store.free_drained_holder(space, &alpha.id).await.unwrap());
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    // A run of the space goes on it.
    assert!(!store.free_drained_holder(space, &alpha.id).await.unwrap());
    assert_eq!(
        store.holder_of(space).await.unwrap(),
        Some(alpha.id.clone())
    );
    let mut ended = going.clone();
    ended.state = RunState::Succeeded;
    ended.exit_code = Some(0);
    ended.finished_at = Some(T0 + 5);
    store.update_run(&ended, RunState::Running).await.unwrap();
    assert!(store.free_drained_holder(space, &alpha.id).await.unwrap());
    assert_eq!(store.holder_of(space).await.unwrap(), None);
}
