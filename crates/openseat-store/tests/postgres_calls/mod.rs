//! Calls of the write methods of 5.1-B2's repositories, each once, on rows
//! made first with recording off: the kinds table test (C37) records the
//! first statement each sends.

use openseat_store::conformance::{
    self as fx, backends, generated::generated, hooks, integrations, mail, notify, runs,
};
use openseat_store::model::{
    AccessRule, Approved, BackendsAtStart, ChangeKind, DeploymentSource, EndWrites, Firing,
    ForeignBundle, HookRotation, MailCount, NodeId, NotifyCaps, NotifySealed, NotifyWait,
    Principal, ProtectionCheck, RebuildSpaceRow, Remain, RemainKind, RunGate, SecretChange, Source,
    Space, SpaceRole, StrayUnit, TakeGate, User,
};
use openseat_store::postgres::PgStore;
use openseat_store::repo::{
    AccessRepo, AddressRepo, BackendRepo, CargoCacheRepo, DeploymentRepo, ForeignBundleRepo,
    GeneratedRepo, HookRepo, ImageRepo, IntegrationRepo, MailRepo, NotifyRepo, RebuildRepo,
    RemainsRepo, RunRepo, ScheduleRepo, SpaceRepo, VariantRepo,
};
use openseat_types::ErrorCode;
use openseat_types::api::backends::BackendState;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::integrations::ConnectionState;
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::api::sources::FollowStop;
use openseat_types::id::{
    BundleId, ConnectionId, ForeignBundleId, GrantId, InstanceId, IntegrationId, MailId, RebuildId,
    RunId, VersionId,
};
use openseat_types::settings::Concurrency;

/// Drops an answer the test does not look at.
/// What a notification's body is made with.
fn notify_facts() -> openseat_store::model::NotifyFacts {
    openseat_store::model::NotifyFacts {
        hub: "hub.example.com".to_owned(),
        space_name: "report".to_owned(),
        space_url: "https://report.apps.example.com/".to_owned(),
        caps: NotifyCaps::STANDARD,
    }
}

fn ignore<T>(_: T) {}

const NOW: i64 = 1_800_000_000_000;

fn hex() -> String {
    super::random_hex()
}

/// A space of `owner`'s, stored.
async fn a_space(store: &PgStore, owner: &User) -> Space {
    let s = fx::space(&format!("s{}", &hex()[..12]), owner);
    store.insert_space(&s).await.unwrap();
    store.space(s.id).await.unwrap().unwrap()
}

fn source_of(space: &Space, integration: IntegrationId, by: &User) -> Source {
    Source {
        space_id: space.id,
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        integration_id: integration,
        repository: "acme/report".to_owned(),
        git_ref: "main".to_owned(),
        path: String::new(),
        set_by: by.id,
        set_at: NOW,
        follow: false,
        tried_commit: None,
        tries: 0,
        tried_given_up: false,
        stopped_reason: None,
        poll_requested_at: None,
        early_polled_at: None,
    }
}

/// Calls `method` if it is one of 5.1-B2's; `false` otherwise. Recording
/// is on when it is called, and is turned off and on again around the
/// rows each call needs.
pub async fn call(store: &PgStore, owner: &User, method: &str) -> bool {
    store.record(false);
    let sp = a_space(store, owner).await;
    let files = fx::bundle(&sp, &format!("sha256:{}", hex()));
    store.insert_bundle(&files).await.unwrap();
    let version = store.insert_version(&fx::version(&files)).await.unwrap();
    let integration = integrations::integration(&format!("i{}", &hex()[..12]));
    store.insert_integration(&integration).await.unwrap();
    let connection = store
        .put_connection(&integrations::connection(owner, &integration))
        .await
        .unwrap();
    let run = runs::run(&version, owner);
    store.insert_run(&run).await.unwrap();
    let output = runs::output(&run);
    store.insert_output(&output).await.unwrap();
    store.record(true);
    match method {
        "insert_space" => store
            .insert_space(&fx::space(&format!("n{}", &hex()[..12]), owner))
            .await
            .unwrap(),
        "update_space" => ignore(store.update_space(&sp).await.unwrap()),
        "delete_space" | "delete_space_cascade" => {
            store.record(false);
            let other = a_space(store, owner).await;
            store.record(true);
            if method == "delete_space" {
                store.delete_space(other.id, other.revision).await.unwrap();
            } else {
                store
                    .delete_space_cascade(other.id, other.revision)
                    .await
                    .unwrap();
            }
        }
        "put_access_rule" => store
            .put_access_rule(&AccessRule {
                created_at: NOW,
                space_id: sp.id,
                principal: Principal::User(owner.id),
                role: SpaceRole::Viewer,
                galaxy_bound: false,
            })
            .await
            .unwrap(),
        "delete_access_rule" => store
            .delete_access_rule(sp.id, Principal::User(owner.id))
            .await
            .unwrap(),
        "replace_access_rules" => store.replace_access_rules(sp.id, &[]).await.unwrap(),
        "write_access" => ignore(store.write_access(&sp, &[], &[]).await.unwrap()),
        "change_secret" => ignore(
            store
                .change_secret(
                    sp.id,
                    &SecretChange::Set {
                        name: "TOKEN".to_owned(),
                        key_id: "k1".to_owned(),
                        ciphertext: vec![1, 2, 3],
                    },
                    NOW,
                )
                .await
                .unwrap(),
        ),
        "change_secret_if" => ignore(
            store
                .change_secret_if(
                    sp.id,
                    &SecretChange::Set {
                        name: "TOKEN".to_owned(),
                        key_id: "k1".to_owned(),
                        ciphertext: vec![1, 2, 3],
                    },
                    false,
                    NOW,
                )
                .await
                .unwrap(),
        ),
        "change_secrets" => ignore(store.change_secrets(sp.id, &[], NOW).await.unwrap()),
        "insert_address" => ignore(
            store
                .insert_address(&fx::alias(&sp, &format!("a{}", &hex()[..12])), 10)
                .await
                .unwrap(),
        ),
        "delete_address" => ignore(store.delete_address(sp.id, "none", NOW).await.unwrap()),
        "set_primary_address" => {
            ignore(store.set_primary_address(sp.id, "none", NOW).await.unwrap())
        }
        "insert_bundle" => store
            .insert_bundle(&fx::bundle(&sp, &format!("sha256:{}", hex())))
            .await
            .unwrap(),
        "delete_bundle" => store.delete_bundle(BundleId::new()).await.unwrap(),
        "lock_space" => store
            .lock_space(&fx::deployment(&files, owner))
            .await
            .unwrap(),
        "update_deployment" => {
            store.record(false);
            let d = fx::deployment(&files, owner);
            store.lock_space(&d).await.unwrap();
            store.record(true);
            ignore(store.update_deployment(&d, d.state).await.unwrap());
        }
        "update_deployment_proving" => {
            store.record(false);
            let d = fx::deployment(&files, owner);
            store.lock_space(&d).await.unwrap();
            store.record(true);
            let mut done = d.clone();
            done.state = openseat_store::model::DeploymentState::Succeeded;
            ignore(
                store
                    .update_deployment_proving(
                        &done,
                        d.state,
                        &openseat_store::model::Proves {
                            environment: openseat_types::id::EnvironmentId::new(),
                            tree: "t.1",
                        },
                    )
                    .await
                    .unwrap(),
            );
        }
        "enqueue_deployment_notify" => {
            store.record(false);
            let d = fx::deployment(&files, owner);
            store.lock_space(&d).await.unwrap();
            store
                .put_notify(&notify::notify_of(&sp, owner), 0, NotifyWait::Keep)
                .await
                .unwrap();
            let mut done = d.clone();
            done.state = openseat_store::model::DeploymentState::Failed;
            store.update_deployment(&done, d.state).await.unwrap();
            store.record(true);
            ignore(
                store
                    .enqueue_deployment_notify(d.id, &notify_facts())
                    .await
                    .unwrap(),
            );
        }
        "end_deployment" | "end_deployment_proving" => {
            store.record(false);
            let d = fx::deployment(&files, owner);
            store.lock_space(&d).await.unwrap();
            store
                .put_notify(&notify::notify_of(&sp, owner), 0, NotifyWait::Keep)
                .await
                .unwrap();
            store.record(true);
            let mut done = d.clone();
            done.state = openseat_store::model::DeploymentState::Failed;
            let facts = notify_facts();
            if method == "end_deployment" {
                ignore(store.end_deployment(&done, d.state, &facts).await.unwrap());
            } else {
                ignore(
                    store
                        .end_deployment_proving(
                            &done,
                            d.state,
                            &openseat_store::model::Proves {
                                environment: openseat_types::id::EnvironmentId::new(),
                                tree: "t.1",
                            },
                            &facts,
                        )
                        .await
                        .unwrap(),
                );
            }
        }
        "insert_change" => store
            .insert_change(&fx::change(&sp, owner, ChangeKind::Settings))
            .await
            .unwrap(),
        "update_change" => {
            store.record(false);
            let c = fx::change(&sp, owner, ChangeKind::Settings);
            store.insert_change(&c).await.unwrap();
            store.record(true);
            ignore(store.update_change(&c, c.state).await.unwrap());
        }
        "insert_version" => ignore(store.insert_version(&fx::version(&files)).await.unwrap()),
        "delete_version" => store.delete_version(version.id, NOW).await.unwrap(),
        "put_foreign_bundle" => ignore(
            store
                .put_foreign_bundle(
                    &ForeignBundle {
                        id: ForeignBundleId::new(),
                        created_at: NOW,
                        space_id: sp.id,
                        format: "zip".to_owned(),
                        size: 10,
                        uploaded_by: owner.id,
                        expires_at: NOW + 1000,
                    },
                    &[],
                    5,
                )
                .await
                .unwrap(),
        ),
        "delete_foreign_bundle" => ignore(
            store
                .delete_foreign_bundle(ForeignBundleId::new())
                .await
                .unwrap(),
        ),
        "put_attachment" => store
            .put_attachment(
                &integrations::attachment_of(&sp, &integration, AttachedAs::Viewer, owner),
                sp.owner,
            )
            .await
            .unwrap(),
        "delete_attachment" => ignore(
            store
                .delete_attachment(sp.id, integration.id, sp.owner)
                .await
                .unwrap(),
        ),
        "owner_changed" => store.owner_changed(sp.id).await.unwrap(),
        "put_grant" => {
            // Nothing is attached, so the grant is refused, after its
            // guards.
            let _ = store
                .put_grant(&integrations::grant_of(owner, &sp, &integration))
                .await;
        }
        "delete_grant" => ignore(store.delete_grant(GrantId::new()).await.unwrap()),
        "touch_grant" => store.touch_grant(GrantId::new(), NOW).await.unwrap(),
        "set_self_access" => store.set_self_access(sp.id, true, NOW).await.unwrap(),
        "update_title_settings_and_self_access" => ignore(
            store
                .update_title_settings_and_self_access(&sp, Some(true))
                .await
                .unwrap(),
        ),
        "set_approved" => store
            .set_approved(sp.id, &Approved::default(), NOW)
            .await
            .unwrap(),
        "insert_integration" => store
            .insert_integration(&integrations::integration(&format!("j{}", &hex()[..12])))
            .await
            .unwrap(),
        "update_integration" => ignore(
            store
                .update_integration(&integration, false, NOW)
                .await
                .unwrap(),
        ),
        "delete_integration" => ignore(
            store
                .delete_integration(IntegrationId::new())
                .await
                .unwrap(),
        ),
        "put_connection" => {
            store.record(false);
            let other = integrations::integration(&format!("k{}", &hex()[..12]));
            store.insert_integration(&other).await.unwrap();
            store.record(true);
            ignore(
                store
                    .put_connection(&integrations::connection(owner, &other))
                    .await
                    .unwrap(),
            );
        }
        "replace_connection_tokens" => ignore(
            store
                .replace_connection_tokens(
                    connection.id,
                    connection.generation,
                    &connection.tokens,
                    NOW,
                )
                .await
                .unwrap(),
        ),
        "set_connection_state" => ignore(
            store
                .set_connection_state(
                    connection.id,
                    connection.generation,
                    ConnectionState::Ok,
                    NOW,
                )
                .await
                .unwrap(),
        ),
        "delete_connection" => ignore(
            store
                .delete_connection(owner.id, IntegrationId::new())
                .await
                .unwrap(),
        ),
        "put_source" => ignore(
            store
                .put_source(&source_of(&sp, integration.id, owner))
                .await
                .unwrap(),
        ),
        "try_followed_commit" => ignore(
            store
                .try_followed_commit(sp.id, 1, "abc", NOW)
                .await
                .unwrap(),
        ),
        "undo_followed_try" => {
            let s = source_of(&sp, integration.id, owner);
            ignore(store.undo_followed_try(sp.id, &s, &s, NOW).await.unwrap());
        }
        "note_tried_commit" => store.note_tried_commit(sp.id, "abc", NOW).await.unwrap(),
        "give_up_tried_commit" => {
            ignore(store.give_up_tried_commit(sp.id, "abc", NOW).await.unwrap())
        }
        "stop_following" => ignore(
            store
                .stop_following(sp.id, None, FollowStop::ConnectionMissing, NOW)
                .await
                .unwrap(),
        ),
        "record_sign_in" => store.record_sign_in(owner.id, NOW).await.unwrap(),
        "delete_source" => ignore(store.delete_source(sp.id).await.unwrap()),
        "set_deployment_source" => {
            store.record(false);
            let d = fx::deployment(&files, owner);
            store.lock_space(&d).await.unwrap();
            store.record(true);
            store
                .set_deployment_source(
                    d.id,
                    &DeploymentSource {
                        repository: "acme/report".to_owned(),
                        git_ref: "main".to_owned(),
                        commit: "abc".to_owned(),
                    },
                )
                .await
                .unwrap();
        }
        "insert_hook" => ignore(
            store
                .insert_hook(&hooks::run_hook(sp.id, owner, "l", &hex()), 10)
                .await
                .unwrap(),
        ),
        "rotate_hook"
        | "delete_hook"
        | "count_hook_call"
        | "record_hook_outcome"
        | "tell_hook_expiring"
        | "reseal_hook" => {
            store.record(false);
            let hook = hooks::git_hook(sp.id, owner, &format!("p{}", &hex()[..8]));
            store.insert_hook(&hook, 10).await.unwrap();
            store.record(true);
            match method {
                "rotate_hook" => ignore(
                    store
                        .rotate_hook(
                            hook.id,
                            &HookRotation {
                                created_by: owner.id,
                                secret_hash: None,
                                secret_key_id: Some("k2".to_owned()),
                                secret_ciphertext: Some(vec![1]),
                                expires_at: None,
                            },
                        )
                        .await
                        .unwrap(),
                ),
                "delete_hook" => ignore(store.delete_hook(hook.id).await.unwrap()),
                "count_hook_call" => {
                    ignore(store.count_hook_call(hook.id, NOW, 5).await.unwrap());
                }
                "record_hook_outcome" => ignore(
                    store
                        .record_hook_outcome(hook.id, "started", NOW)
                        .await
                        .unwrap(),
                ),
                "tell_hook_expiring" => ignore(store.tell_hook_expiring(hook.id).await.unwrap()),
                _ => ignore(store.reseal_hook(hook.id, "k1", "k2", &[1]).await.unwrap()),
            }
        }
        "request_poll" | "claim_early_poll" => {
            store.record(false);
            store
                .put_source(&source_of(&sp, integration.id, owner))
                .await
                .unwrap();
            store.record(true);
            if method == "request_poll" {
                ignore(store.request_poll(sp.id, NOW).await.unwrap());
            } else {
                ignore(store.claim_early_poll(sp.id, NOW, 60_000).await.unwrap());
            }
        }
        "put_notify" => ignore(
            store
                .put_notify(&notify::notify_of(&sp, owner), 0, NotifyWait::Keep)
                .await
                .unwrap(),
        ),
        "enqueue_notify_test" => {
            store.record(false);
            store
                .put_notify(&notify::notify_of(&sp, owner), 0, NotifyWait::Keep)
                .await
                .unwrap();
            store.record(true);
            ignore(
                store
                    .enqueue_notify_test(sp.id, &notify_facts(), NOW)
                    .await
                    .unwrap(),
            );
        }
        "tell_notify" => {
            store.record(false);
            store
                .put_notify(&notify::notify_of(&sp, owner), 0, NotifyWait::Keep)
                .await
                .unwrap();
            store.record(true);
            ignore(
                store
                    .tell_notify(sp.id, openseat_store::model::NotifyTold::Failed, NOW)
                    .await
                    .unwrap(),
            );
        }
        "clear_notify"
        | "enqueue_notify"
        | "notify_delivered"
        | "notify_retry"
        | "notify_give_up"
        | "give_up_old_notify_rows"
        | "reseal_notify" => {
            store.record(false);
            store
                .put_notify(&notify::notify_of(&sp, owner), 0, NotifyWait::Keep)
                .await
                .unwrap();
            store
                .enqueue_notify(sp.id, "run.ended", "{}", NOW, &NotifyCaps::STANDARD)
                .await
                .unwrap();
            let row = store.notify_rows(sp.id).await.unwrap()[0].id;
            store.record(true);
            match method {
                "clear_notify" => ignore(store.clear_notify(sp.id, None).await.unwrap()),
                "enqueue_notify" => ignore(
                    store
                        .enqueue_notify(sp.id, "run.ended", "{}", NOW, &NotifyCaps::STANDARD)
                        .await
                        .unwrap(),
                ),
                "notify_delivered" => ignore(
                    store
                        .notify_delivered(sp.id, 1, row, "200", NOW)
                        .await
                        .unwrap(),
                ),
                "notify_retry" => ignore(
                    store
                        .notify_retry(sp.id, 1, row, NOW, "timeout", NOW)
                        .await
                        .unwrap(),
                ),
                "notify_give_up" => ignore(
                    store
                        .notify_give_up(sp.id, 1, row, NOW, "gone", NOW)
                        .await
                        .unwrap(),
                ),
                "give_up_old_notify_rows" => ignore(
                    store
                        .give_up_old_notify_rows(NOW, "expired", NOW)
                        .await
                        .unwrap(),
                ),
                _ => ignore(
                    store
                        .reseal_notify(sp.id, NotifySealed::Address, "k1", "k2", &[1])
                        .await
                        .unwrap(),
                ),
            }
        }
        "insert_generated_value_if_absent" => assert!(
            store
                .insert_generated_value_if_absent(&generated(sp.id, "MADE", b"sealed"))
                .await
                .unwrap()
        ),
        "reseal_generated_value" => ignore(
            store
                .reseal_generated_value(sp.id, "MADE", "k1", "k2", &[1])
                .await
                .unwrap(),
        ),
        "next_cargo_cache_generation" => {
            assert_eq!(store.next_cargo_cache_generation(sp.id).await, Ok(1));
        }
        "reseal_secret" => ignore(
            store
                .reseal_secret(sp.id, "TOKEN", "k1", "k2", &[1])
                .await
                .unwrap(),
        ),
        "reseal_integration_secret" => ignore(
            store
                .reseal_integration_secret(IntegrationId::new(), "k1", "k2", &[1])
                .await
                .unwrap(),
        ),
        "reseal_connection" => ignore(
            store
                .reseal_connection(ConnectionId::new(), 1, &connection.tokens)
                .await
                .unwrap(),
        ),
        "put_mail_settings" => ignore(
            store
                .put_mail_settings(&mail::settings(sp.id, owner.id, &["owner"], &[]), 0)
                .await
                .unwrap(),
        ),
        "end_run" => {
            let ended = openseat_store::model::Run {
                state: RunState::Failed,
                finished_at: Some(NOW),
                ..run.clone()
            };
            ignore(
                store
                    .end_run(&ended, RunState::Queued, &EndWrites::default())
                    .await
                    .unwrap(),
            );
        }
        "end_run_as" => {
            let ended = openseat_store::model::Run {
                state: RunState::Failed,
                finished_at: Some(NOW),
                ..run.clone()
            };
            // The run waits and names another member: nothing is written.
            ignore(
                store
                    .end_run_as(
                        &ended,
                        &EndWrites::default(),
                        &NodeId("node-9".to_owned()),
                        None,
                    )
                    .await
                    .unwrap(),
            );
        }
        "request_run" => ignore(
            store
                .request_run(
                    &runs::run(&version, owner),
                    RunGate {
                        concurrency: Concurrency::Allow,
                        queue: 9,
                    },
                )
                .await
                .unwrap(),
        ),
        "take_run" => ignore(
            store
                .take_run(
                    &run,
                    &NodeId("node-1".to_owned()),
                    TakeGate {
                        one: false,
                        per_space: Some(1),
                        concurrency: Concurrency::Queue,
                    },
                    false,
                )
                .await
                .unwrap(),
        ),
        "set_run_deadline" => ignore(
            store
                .set_run_deadline(run.id, &NodeId("node-1".to_owned()), true)
                .await
                .unwrap(),
        ),
        "move_run" => ignore(
            store
                .move_run(
                    run.id,
                    &NodeId("node-1".to_owned()),
                    &NodeId("node-2".to_owned()),
                )
                .await
                .unwrap(),
        ),
        "insert_output_as" => ignore(
            store
                .insert_output_as(&output, &NodeId("node-1".to_owned()))
                .await
                .unwrap(),
        ),
        "publish_output_as" => ignore(
            store
                .publish_output_as(output.id, &NodeId("node-1".to_owned()), NOW)
                .await
                .unwrap(),
        ),
        "fire_run" => ignore(
            store
                .fire_run(
                    sp.id,
                    &Firing {
                        variant: String::new(),
                        key: "k".to_owned(),
                        at: NOW,
                        next_at: NOW + 1000,
                    },
                    &runs::run(&version, owner),
                    RunGate {
                        concurrency: Concurrency::Allow,
                        queue: 9,
                    },
                    NOW,
                )
                .await
                .unwrap(),
        ),
        "enqueue_follow_mail" => store
            .enqueue_follow_mail(sp.id, owner.id, "abc", ErrorCode::RunCancelled, None, NOW)
            .await
            .unwrap(),
        "mark_mail_done" => store.mark_mail_done(RunId::new(), &[], 0).await.unwrap(),
        "delete_mail" => store.delete_mail(&[MailId::new()]).await.unwrap(),
        "postpone_mail" => store
            .postpone_mail(&[MailId::new()], 1, NOW, &[], 0)
            .await
            .unwrap(),
        "add_mail_count" => ignore(
            store
                .add_mail_count(None, NOW, MailCount::default())
                .await
                .unwrap(),
        ),
        "delete_mail_counts_before" => ignore(store.delete_mail_counts_before(NOW).await.unwrap()),
        "set_mail_off" => ignore(store.set_mail_off(owner.id, true, NOW).await.unwrap()),
        "insert_run" => store.insert_run(&runs::run(&version, owner)).await.unwrap(),
        "update_run" => ignore(store.update_run(&run, run.state).await.unwrap()),
        "update_run_as" => ignore(
            store
                .update_run_as(&run, run.state, &NodeId(run.node_id.clone()))
                .await
                .unwrap(),
        ),
        "prune_runs" => ignore(store.prune_runs(sp.id, 100, NOW).await.unwrap()),
        "set_deployment_run" => {
            store.record(false);
            let d = fx::deployment(&files, owner);
            store.lock_space(&d).await.unwrap();
            store.record(true);
            store.set_deployment_run(d.id, run.id).await.unwrap();
        }
        "insert_output" => {
            store.record(false);
            let other = runs::run(&version, owner);
            store.insert_run(&other).await.unwrap();
            store.record(true);
            store.insert_output(&runs::output(&other)).await.unwrap();
        }
        "publish_output" => ignore(store.publish_output(output.id, NOW).await.unwrap()),
        "activate_job_version" => ignore(store.activate_job_version(&sp, None).await.unwrap()),
        "activate_job_version_with" => ignore(
            store
                .activate_job_version_with(&sp, None, &[])
                .await
                .unwrap(),
        ),
        "delete_output" => store.delete_output(output.id).await.unwrap(),
        "put_stray_unit" => store
            .put_stray_unit(
                &StrayUnit {
                    run_id: run.id,
                    space_id: sp.id,
                    instance_id: InstanceId::new(),
                    until: NOW + 1000,
                },
                NOW,
            )
            .await
            .unwrap(),
        "delete_stray_unit" => store.delete_stray_unit(RunId::new()).await.unwrap(),
        "forget_schedule_nexts" => store.forget_schedule_nexts().await.unwrap(),
        "set_schedule_next" => ignore(store.set_schedule_next(sp.id, "", 1, NOW).await.unwrap()),
        "set_schedule_paused" => ignore(
            store
                .set_schedule_paused(sp.id, "", true, NOW)
                .await
                .unwrap(),
        ),
        "fire_schedule" => ignore(
            store
                .fire_schedule(
                    sp.id,
                    &Firing {
                        variant: String::new(),
                        key: "k".to_owned(),
                        at: NOW,
                        next_at: NOW + 1000,
                    },
                    None,
                    NOW,
                )
                .await
                .unwrap(),
        ),
        "reset_schedule_mark" => ignore(
            store
                .reset_schedule_mark(sp.id, "", NOW, NOW)
                .await
                .unwrap(),
        ),
        "purge_gone_variants" => {
            // A variant's mail settings put the space on the list.
            store.record(false);
            let mut kept = mail::settings(sp.id, owner.id, &["owner"], &[]);
            kept.variant = "gone".to_owned();
            store.put_mail_settings(&kept, 0).await.unwrap();
            store.record(true);
            ignore(store.purge_gone_variants(NOW).await.unwrap());
        }
        "sync_backends" => ignore(
            store
                .sync_backends(&backends::configured(&[("local", "process")]), NOW)
                .await
                .unwrap(),
        ),
        "set_backend_state" => {
            store.record(false);
            let named = format!("b{}", &hex()[..8]);
            store
                .sync_backends(&backends::configured(&[(named.as_str(), "process")]), NOW)
                .await
                .unwrap();
            store.record(true);
            ignore(
                store
                    .set_backend_state(&named, BackendState::Closed, Some(owner.id), NOW)
                    .await
                    .unwrap(),
            );
        }
        "record_backends_at_start" => {
            let configured = backends::configured(&[("local", "process")]);
            ignore(
                store
                    .record_backends_at_start(BackendsAtStart {
                        configured: &configured,
                        default: "local",
                        default_takes_spaces: true,
                        now: NOW,
                    })
                    .await
                    .unwrap(),
            );
        }
        "assign_before_first_start" => ignore(
            store
                .assign_before_first_start("local", None, NOW)
                .await
                .unwrap(),
        ),
        "assign_unassigned" => ignore(store.assign_unassigned("local", NOW).await.unwrap()),
        "record_space_backend" => ignore(store.record_space_backend(sp.id, "local").await.unwrap()),
        "set_space_backend" => {
            // The space has no backend: a conflict, after the statement.
            let _ = store.set_space_backend(sp.id, "a", "b").await;
        }
        "update_space_moved" => {
            // The space has no backend: a conflict, after the guard.
            let _ = store.update_space_moved(&sp, "a", "b").await;
        }
        "move_queued_runs" => ignore(
            store
                .move_queued_runs(sp.id, "b", VersionId::new(), 2, NOW)
                .await
                .unwrap(),
        ),
        "record_protections" => store
            .record_protections(&ProtectionCheck {
                backend: "local".to_owned(),
                kind: "process".to_owned(),
                checked_at: NOW,
                hub_version: "0".to_owned(),
                kind_version: "0".to_owned(),
                result: "{}".to_owned(),
            })
            .await
            .unwrap(),
        "insert_rebuild" => ignore(
            store
                .insert_rebuild(&backends::rebuild(owner), &[])
                .await
                .unwrap(),
        ),
        "update_rebuild_space" => {
            let row: RebuildSpaceRow = backends::rebuild_space(&backends::rebuild(owner), &sp, 0);
            // No such rebuild: refused, after the statements.
            let _ = store.update_rebuild_space(&row, NOW).await;
        }
        "finish_rebuild" => {
            let _ = store
                .finish_rebuild(RebuildId::new(), RebuildState::Finished, NOW)
                .await;
        }
        "end_rebuild" => {
            let _ = store
                .end_rebuild(
                    RebuildId::new(),
                    RebuildState::Cancelled,
                    RebuildSpaceState::Skipped,
                    "stopped",
                    NOW,
                )
                .await;
        }
        "allocate_container_uid" => ignore(
            store
                .allocate_container_uid(sp.id, 10_000, 60_000)
                .await
                .unwrap(),
        ),
        "record_image" => store
            .record_image(&fx::images::image("containers", &hex(), "default"))
            .await
            .unwrap(),
        "forget_images" => ignore(store.forget_images("containers", &[hex()]).await.unwrap()),
        "delete_space_leaving" => {
            store.record(false);
            let other = a_space(store, owner).await;
            store.record(true);
            let left = Remain::new(other.id, "x", Some("b"), RemainKind::Data, None, NOW);
            let event = openseat_types::event::Event::new("space.deleted", NOW).space(other.id);
            assert!(
                store
                    .delete_space_leaving(other.id, other.revision, &[left], &event)
                    .await
                    .unwrap()
            );
        }
        "insert_remain" => ignore(
            store
                .insert_remain(&Remain::new(
                    sp.id,
                    "x",
                    Some("b"),
                    RemainKind::Data,
                    None,
                    NOW,
                ))
                .await
                .unwrap(),
        ),
        "note_remain_try" => {
            // No such row: refused, after the statement.
            let left = Remain::new(sp.id, "x", Some("c"), RemainKind::Data, None, NOW);
            let _ = store.note_remain_try(&left, NOW, "busy").await;
        }
        "delete_remain" => ignore(
            store
                .delete_remain(&Remain::new(sp.id, "x", None, RemainKind::Files, None, NOW))
                .await
                .unwrap(),
        ),
        "update_rebuild_space_remains" => {
            let row: RebuildSpaceRow = backends::rebuild_space(&backends::rebuild(owner), &sp, 0);
            let on_b = Remain::new(sp.id, "x", Some("b"), RemainKind::Data, None, NOW);
            // No such rebuild: refused, after the statements.
            let _ = store
                .update_rebuild_space_remains(
                    &row,
                    NOW,
                    std::slice::from_ref(&on_b),
                    std::slice::from_ref(&on_b),
                )
                .await;
        }
        _ => return false,
    }
    true
}
