//! Moving a space to another backend (stage 4, C57 as amended by C78),
//! with two `test` fakes, `a` and `b`, that share the neutral form of a
//! handed-over space. A Hub stopped during a move is a runtime of its own
//! that is shut down while an operation of the move waits; the next Hub
//! starts on the same host.

mod common;

use common::*;
use openseat_deploy::approval::{self, Part};
use openseat_deploy::moving::{DEPLOYING, DRAINING, GIVEN_BACK, HANDED_OVER, STOPPING, TAKEN};
use openseat_dispatch::{Clock, InstanceState, Request};
use openseat_exec::fake::{Behaviour, Call, FakeBackend};
use openseat_exec::set::Records;
use openseat_exec::{Capabilities, Established, Protection};
use openseat_store::model::{DeploymentState, Space, SpaceMail, User};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, EventRepo, IntegrationRepo, MailRepo, RebuildRepo, RemainsRepo,
    RunRepo, SpaceRepo, UserRepo,
};
use openseat_types::api::rebuilds::{Rebuild, RebuildRequest, RebuildSpaceState, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{RebuildId, SpaceId, UserId};
use std::sync::Arc;
use std::time::Duration;

/// Two backends over fakes that share the neutral form, an administrator,
/// and a space of the test's user deployed on `a`.
struct Moving {
    hub: Hub,
    b: Scripted,
    admin: UserId,
    space: Space,
}

async fn admin(hub: &Hub) -> UserId {
    let user = User {
        id: UserId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        name: "operator".into(),
        email: None,
        role: openseat_store::model::ServerRole::Admin,
        password_hash: Some("x".into()),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    };
    hub.store.insert_user(&user).await.unwrap();
    user.id
}

async fn moving() -> Moving {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.fake.share_moving_with(&b.fake);
    let admin = admin(&hub).await;
    let space = hub.space("sales").await;
    hub.deploy(space.id, &fastapi_files(&project("sales", ""), MAIN_PY))
        .await;
    let space = hub.reload(space.id).await;
    assert_eq!(space.backend.as_deref(), Some("a"));
    Moving {
        hub,
        b,
        admin,
        space,
    }
}

fn to_b(names: &[&str]) -> RebuildRequest {
    RebuildRequest {
        spaces: names.iter().map(|n| n.parse().unwrap()).collect(),
        to_backend: Some("b".into()),
        ..RebuildRequest::default()
    }
}

/// Waits until the rebuild is over and its spaces have their end.
async fn ended(hub: &Hub, id: RebuildId) -> Rebuild {
    for _ in 0..4000 {
        let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
        if rebuild.state != RebuildState::Running
            && rebuild.spaces.iter().all(|s| {
                !matches!(
                    s.state,
                    RebuildSpaceState::Waiting | RebuildSpaceState::Deploying
                )
            })
        {
            return rebuild;
        }
        hub.breathe().await;
    }
    panic!(
        "the rebuild did not end: {:?}",
        hub.deployer.rebuild(id).await.unwrap()
    );
}

async fn phase_of(hub: &Hub, id: RebuildId) -> Option<String> {
    let (_, rows) = hub.store.rebuild(id).await.unwrap().unwrap();
    rows[0].phase.clone()
}

/// The space is on `b` with its data, and serves there; nothing of it is
/// left on `a` or in the neutral form.
async fn assert_moved(hub: &Hub, b: &Scripted, space: SpaceId, files: Option<&[&str]>) {
    let stored = hub.reload(space).await;
    assert_eq!(stored.backend.as_deref(), Some("b"));
    assert_eq!(
        hub.active_version(space).await.backend.as_deref(),
        Some("b")
    );
    assert!(!hub.fake.handed_over(space), "left in the neutral form");
    assert_eq!(hub.fake.space_files(space), None, "left on `a`");
    let on_b = b.fake.space_files(space).expect("a directory on `b`");
    if let Some(files) = files {
        assert_eq!(on_b.keys().map(String::as_str).collect::<Vec<_>>(), files);
    }
    serves_on(hub, space, &b.fake).await;
}

/// The space is on `a` with its data, and serves there; nothing of it is
/// on `b` or in the neutral form.
async fn assert_back(hub: &Hub, b: &Scripted, space: SpaceId, files: &[&str]) {
    let stored = hub.reload(space).await;
    assert_eq!(stored.backend.as_deref(), Some("a"));
    assert_eq!(
        hub.active_version(space).await.backend.as_deref(),
        Some("a")
    );
    assert!(!hub.fake.handed_over(space), "left in the neutral form");
    assert_eq!(b.fake.space_files(space), None, "left on `b`");
    let on_a = hub.fake.space_files(space).expect("a directory on `a`");
    assert_eq!(on_a.keys().map(String::as_str).collect::<Vec<_>>(), files);
    serves_on(hub, space, &hub.fake).await;
}

/// A request is served by an instance on `fake`, and none of the space
/// runs on the other backend.
async fn serves_on(hub: &Hub, space: SpaceId, fake: &FakeBackend) {
    let d = hub.dispatcher.clone();
    let asked = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    hub.until("the request to be answered", || async {
        asked.is_finished()
    })
    .await;
    let acquired = asked.await.unwrap();
    assert!(
        acquired.refused().is_none(),
        "the request was refused: {:?}",
        acquired.refused()
    );
    let ready = hub.instances(space, InstanceState::Ready);
    assert!(!ready.is_empty());
    for instance in ready {
        assert!(
            fake.specs().iter().any(|s| s.instance_id == instance),
            "an instance runs on the other backend"
        );
    }
}

fn starts(fake: &FakeBackend) -> usize {
    fake.calls()
        .iter()
        .filter(|c| matches!(c, Call::Start { .. }))
        .count()
}

/// [4.1-E] A space whose data directory is still empty after its
/// instances drained moves as a deployment on the target, with no failed
/// request; `space.moved` says that nothing was handed over, and the
/// move approves nothing for the owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_with_an_empty_data_directory_moves_with_no_failed_request() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    // The deployment made the directory, and nothing wrote to it.
    assert_eq!(hub.fake.space_files(space.id), Some(Default::default()));
    let approved = hub.store.space_hub(space.id).await.unwrap().approved;
    let first_version = hub.active_version(space.id).await;

    // Requests keep coming while the space moves.
    let asking = {
        let d = hub.dispatcher.clone();
        let id = space.id;
        tokio::spawn(async move {
            let mut refused = Vec::new();
            for _ in 0..40 {
                let acquired = d.acquire(id, Request::held()).await;
                if let Some(code) = acquired.refused() {
                    refused.push(code);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            refused
        })
    };
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    assert_eq!(rebuild.to_backend.as_deref(), Some("b"));
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    assert_eq!(done.spaces[0].phase, None);
    assert_eq!(asking.await.unwrap(), Vec::<ErrorCode>::new());

    assert_moved(&hub, &b, space.id, Some(&[])).await;
    // Nothing was handed over.
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::HandOverSpace { .. }))
    );
    let moved = hub.events.last("space.moved").unwrap();
    assert_eq!(moved.actor_id, Some(admin));
    let detail = moved.detail;
    assert_eq!(detail["from"], "a");
    assert_eq!(detail["to"], "b");
    assert_eq!(detail["handed_over"], false);
    assert_eq!(detail["rebuild"], rebuild.id.to_string());
    // The administrator's deployment kept the settings and approved
    // nothing; the owner's approval names the old backend.
    let deployment = hub.deployment(done.spaces[0].deployment_id.unwrap()).await;
    assert!(deployment.keep_settings);
    assert_eq!(deployment.user_id, admin);
    let after = hub.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(after, approved);
    let moved_space = hub.reload(space.id).await;
    assert!(approval::differing(&after, &moved_space).contains(&Part::Backend));

    // [4.1-E] A rollback to the version before the move fails with
    // `backend.mismatch`.
    let refused = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendMismatch);
    assert_eq!(first_version.backend.as_deref(), Some("a"));
    assert_eq!(hub.reload(space.id).await.backend.as_deref(), Some("b"));
    let _ = b;
}

/// [4.1-E] A space with a file in its data directory is stopped after a
/// notice; its instance on `b` reads the same file and writes another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_with_data_is_stopped_after_a_notice_and_its_data_moves() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
    assert_eq!(
        b.fake.space_files(space.id).unwrap()["notes.txt"],
        "kept",
        "the instance on `b` reads the same file"
    );
    b.fake
        .write_space_file(space.id, "more.txt", "written on b");
    assert_eq!(b.fake.space_files(space.id).unwrap().len(), 2);

    let lines = hub.log_lines(done.spaces[0].deployment_id.unwrap());
    let notice = lines
        .iter()
        .position(|l| l.contains("notice:") && l.contains("stops now"))
        .unwrap_or_else(|| panic!("no notice in {lines:?}"));
    let handed = lines
        .iter()
        .position(|l| l.contains("handed the space's data over"))
        .unwrap();
    assert!(notice < handed);
    // Emptiness was asked after the old instance was stopped.
    let calls = hub.fake.calls();
    let stopped = calls
        .iter()
        .rposition(|c| matches!(c, Call::Stop { .. }))
        .unwrap();
    let asked = calls
        .iter()
        .rposition(|c| matches!(c, Call::SpaceDataEmpty { space: s } if *s == space.id))
        .unwrap();
    assert!(stopped < asked, "{calls:?}");
    let detail = hub.events.last("space.moved").unwrap().detail;
    assert_eq!(detail["handed_over"], true);
}

/// [4.1-E] While a move holds a space, a request does not start an
/// instance of it on either backend, and a deployment of it waits for the
/// gate; it goes on, to `b`, once the move has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_a_move_holds_a_space_nothing_of_it_starts_and_a_deployment_waits() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.pause_move_operation("take_space", space.id, true);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move to wait in `take`", || async {
        b.fake.waits_in("take_space", space.id)
    })
    .await;
    assert_eq!(phase_of(&hub, rebuild.id).await.as_deref(), Some(TAKEN));
    // The records say the move is under way (C147(4)): a kind does not
    // name its neutral form as one nothing explains.
    let records = openseat_deploy::StoreRecords::new(hub.store.clone());
    assert_eq!(records.move_under_way(space.id).await.unwrap(), Some(true));
    let (starts_a, starts_b) = (starts(&hub.fake), starts(&b.fake));
    let d = hub.dispatcher.clone();
    let id = space.id;
    let asked = tokio::spawn(async move { d.acquire(id, Request::held()).await });
    // The owner's deployment waits until the move has ended.
    let bundle = hub
        .upload(space.id, &fastapi_files(&project("sales", ""), "# next\n"))
        .await;
    let deploying = {
        let deployer = hub.deployer.clone();
        let (id, user) = (space.id, hub.user);
        tokio::spawn(async move { deployer.create_deployment(id, bundle, user, true).await })
    };
    for _ in 0..50 {
        hub.breathe().await;
    }
    assert!(!asked.is_finished(), "the request waits");
    assert!(!deploying.is_finished(), "the deployment waits");
    assert_eq!(starts(&hub.fake), starts_a);
    assert_eq!(starts(&b.fake), starts_b);

    b.fake.pause_move_operation("take_space", space.id, false);
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    assert_eq!(records.move_under_way(space.id).await.unwrap(), Some(false));
    assert!(asked.await.unwrap().refused().is_none());
    let deployment = deploying.await.unwrap().unwrap();
    let next = hub.finish(deployment.id).await;
    assert_eq!(
        next.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&next)
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
    assert_eq!(
        hub.active_version(space.id).await.id,
        next.version_id.unwrap()
    );
}

/// [4.1-E] A failure of each step of a move, injected: the space ends on
/// one side with its data, never on both, never on neither. The failure is
/// a refusal by a rule, which changed nothing: the undo goes on past it
/// (C119). One that may have changed something is asked again, see
/// `a_hand_over_cut_off_part_way_is_finished_before_the_undo`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_that_fails_at_each_step_leaves_the_space_on_one_side_with_its_data() {
    let failure = || openseat_exec::error::refused("the step", "the fake says no");
    // (what fails, whether the space ends on `b`)
    let cases: [(&str, bool); 5] = [
        ("space_data_empty", false),
        ("hand_over_space", false),
        ("take_space", false),
        ("start on b", false),
        ("nothing", true),
    ];
    for (what, moves) in cases {
        let Moving {
            hub,
            b,
            admin,
            space,
        } = moving().await;
        hub.fake.write_space_file(space.id, "notes.txt", "kept");
        match what {
            "space_data_empty" | "hand_over_space" => {
                hub.fake.set_move_error_of(what, Some(failure()));
            }
            "take_space" => b.fake.set_move_error_of("take_space", Some(failure())),
            "start on b" => b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 }),
            _ => {}
        }
        let rebuild = hub
            .deployer
            .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
            .await
            .unwrap();
        let done = ended(&hub, rebuild.id).await;
        let row = &done.spaces[0];
        assert_eq!(row.phase, None, "{what}");
        if moves {
            assert_eq!(row.state, RebuildSpaceState::Succeeded, "{what}: {row:?}");
            assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
        } else {
            assert_eq!(row.state, RebuildSpaceState::Failed, "{what}: {row:?}");
            assert!(
                row.reason.as_deref().unwrap_or("").contains("undone"),
                "{what}: {row:?}"
            );
            assert_back(&hub, &b, space.id, &["notes.txt"]).await;
            assert!(hub.events.last("space.moved").is_none());
        }
    }
}

/// [4.1-E] When the data cannot be given back, the space stays held,
/// with its phase stored, and is served by no backend; the Hub tries
/// again, and once the source takes the data back the space serves there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_whose_data_cannot_be_taken_back_yet_tries_again() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    let failure = || Error::new(ErrorCode::InstanceLost, "the fake says no");
    b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    hub.fake.set_move_error_of("take_space", Some(failure()));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the deployment to fail", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        match rows[0].deployment_id {
            Some(id) => hub.deployment(id).await.state.is_terminal(),
            None => false,
        }
    })
    .await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    // The data is in the neutral form, held: on neither backend, and
    // the row still says where the move was.
    assert!(hub.fake.handed_over(space.id));
    assert_eq!(b.fake.space_files(space.id), None);
    assert_eq!(hub.fake.space_files(space.id), None);
    // The undo stored its progress (C114): `b` handed the data back.
    assert_eq!(
        phase_of(&hub, rebuild.id).await.as_deref(),
        Some(GIVEN_BACK)
    );
    assert!(hub.instances(space.id, InstanceState::Ready).is_empty());
    // C119 (A7): an operator sees the tries, when, and the error, in the
    // row of the rebuild and in `admin status`.
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    let reason = rows[0].reason.clone().unwrap_or_default();
    assert!(
        reason.contains("tried 1 time(s), last at ") && reason.contains("the fake says no"),
        "{reason}"
    );
    hub.clock.advance(Duration::from_secs(2));
    hub.until("a second try", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        rows[0]
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("tried 2 time(s)"))
    })
    .await;
    let held = hub.deployer.held_moves();
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(
        held[0].contains("`sales`")
            && held[0].contains("from `a` to `b`")
            && held[0].contains("tried 2 time(s)")
            && held[0].contains("the fake says no"),
        "{held:?}"
    );

    hub.fake.set_move_error_of("take_space", None);
    // The task that drives rebuilds tries again after its pauses.
    for _ in 0..4000 {
        hub.clock.advance(Duration::from_secs(61));
        let _ = hub.deployer.rebuild(rebuild.id).await;
        hub.breathe().await;
        if hub.fake.space_files(space.id).is_some() {
            break;
        }
    }
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Failed);
    assert_eq!(done.spaces[0].phase, None);
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C156(3), C155: a move's second look at the space, once its own
/// deployment exists, can fail at the store. The move then cannot tell
/// whether another version became active: its deployment is cancelled
/// and recorded through the move, and the move is undone by its usual
/// ending. The space is back on `a` with its data. Before, the failed
/// read left the turn with the move begun and its deployment running
/// and recorded nowhere. The read is held and then failed while the move
/// waits in an operation on the target. Mutation caught: the read's
/// failure returned from the turn (the move then goes on to `b`).
#[tokio::test(flavor = "current_thread")]
async fn a_move_that_cannot_take_its_second_look_is_cancelled_and_undone() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.pause_move_operation("take_space", space.id, true);
    let once = std::sync::atomic::AtomicBool::new(false);
    let store = hub.store.clone();
    hub.events.on_event(Some(Box::new(move |event| {
        if event.kind == "deployment.queued"
            && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            store.hold("space", 1);
        }
    })));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until(
        "the move to wait in `take`, and its second look",
        || async { b.fake.waits_in("take_space", space.id) && hub.store.held("space") == 1 },
    )
    .await;
    // The read fails: the one that is held, and no other. The move's own
    // task and its deployment's read the space too, and so does this test
    // when it asks for the rebuild; a fault set for the next read that
    // succeeds was taken by one of those on a slow database, while the
    // held read was still on its way.
    hub.store.let_go_and_lose("space");
    // The move's first phase stored its deployment already. The take is
    // let go only once the rebuild has asked that deployment to stop: the
    // deployment sees a cancel only between the steps of the move, and a
    // take that ended before the cancel was asked left no step to see it
    // at. On a slow database the read that was let go took longer than
    // the test's own reads, and the move went on to `b`.
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    let moved_by = rows[0].deployment_id.unwrap();
    hub.until("the rebuild to ask its deployment to stop", || async {
        hub.deployer.cancel_asked(moved_by)
    })
    .await;
    hub.events.on_event(None);
    b.fake.pause_move_operation("take_space", space.id, false);
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Failed, "{done:?}");
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    let deployment = hub
        .store
        .deployment(rows[0].deployment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        deployment.state,
        DeploymentState::Cancelled,
        "{deployment:?}"
    );
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// [4.1-E] A cancel of the rebuild during a move lets the move end as it
/// would have; a cancel of the move's deployment undoes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_lets_the_move_end_and_a_cancelled_deployment_undoes_it() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.pause_move_operation("take_space", space.id, true);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move to wait in `take`", || async {
        b.fake.waits_in("take_space", space.id)
    })
    .await;
    let cancelled = hub
        .deployer
        .cancel_rebuild(rebuild.id, admin)
        .await
        .unwrap();
    assert_eq!(cancelled.state, RebuildState::Cancelled);
    assert_eq!(cancelled.spaces[0].state, RebuildSpaceState::Deploying);
    b.fake.pause_move_operation("take_space", space.id, false);
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.state, RebuildState::Cancelled);
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;

    // The deployment of a move is cancelled: the space goes back.
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.push_behaviour(Behaviour::NeverReady);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move to start on `b`", || async {
        phase_of(&hub, rebuild.id).await.as_deref() == Some(DEPLOYING) && starts(&b.fake) > 0
    })
    .await;
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    hub.deployer
        .cancel_deployment(rows[0].deployment_id.unwrap())
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Failed);
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;

    // C114(4): a cancel while an operation of the move is under way waits
    // for it to end; nothing is given back meanwhile.
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.pause_move_operation("take_space", space.id, true);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move to wait in `take`", || async {
        b.fake.waits_in("take_space", space.id)
    })
    .await;
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    hub.deployer
        .cancel_deployment(rows[0].deployment_id.unwrap())
        .await
        .unwrap();
    for _ in 0..50 {
        hub.breathe().await;
    }
    assert!(b.fake.waits_in("take_space", space.id), "the take goes on");
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::TakeSpace { space: s } if *s == space.id)),
        "the source took the data back while the target took it: {:?}",
        hub.fake.calls()
    );
    assert!(
        !b.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::HandOverSpace { space: s } if *s == space.id)),
        "{:?}",
        b.fake.calls()
    );
    b.fake.pause_move_operation("take_space", space.id, false);
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Failed);
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C114(2): an undo that cannot finish is tried again without end, with
/// the pauses of a rebuild. It holds up neither the next space of its
/// rebuild nor a later rebuild, and once the source takes data again the
/// space is back there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_that_cannot_finish_is_tried_again_without_end_and_holds_up_nothing_else() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    let zeta = hub.space("zeta").await;
    hub.deploy(zeta.id, &fastapi_files(&project("zeta", ""), MAIN_PY))
        .await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    hub.fake.set_move_error_of(
        "take_space",
        Some(Error::new(ErrorCode::InstanceLost, "the fake says no")),
    );
    let rebuild = hub
        .deployer
        .start_rebuild(
            admin,
            to_b(&["sales", "zeta"]),
            &|_| true,
            &|_| true,
            &|_| true,
        )
        .await
        .unwrap();
    // The next space moves, and the rebuild ends, with no time passing.
    hub.until("the rebuild to go on past the stuck move", || async {
        let (row, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        row.state != RebuildState::Running
            && rows
                .iter()
                .any(|r| r.space_id == zeta.id && r.state == RebuildSpaceState::Succeeded)
    })
    .await;
    assert_moved(&hub, &b, zeta.id, Some(&[])).await;
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    let stuck = rows.iter().find(|r| r.space_id == space.id).unwrap();
    assert_eq!(stuck.state, RebuildSpaceState::Deploying);
    assert!(stuck.phase.is_some(), "{stuck:?}");
    assert!(hub.fake.handed_over(space.id));

    // A later rebuild is not held up.
    let later = hub
        .deployer
        .start_rebuild(
            admin,
            RebuildRequest {
                spaces: vec!["zeta".parse().unwrap()],
                ..RebuildRequest::default()
            },
            &|_| true,
            &|_| true,
            &|_| true,
        )
        .await
        .unwrap();
    let done = ended(&hub, later.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);

    // Many more tries than a rebuild's own pauses: the data stays with the
    // Hub's user, and nothing serves the space.
    let tries = || {
        hub.fake
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::TakeSpace { space: s } if *s == space.id))
            .count()
    };
    // Each pause that passes is followed by a try, which is waited for:
    // on a slow host a try takes longer than a few breaths, and time that
    // passes while it is under way shortens no pause.
    for _ in 0..12 {
        let before = tries();
        hub.clock.advance(Duration::from_secs(61));
        for _ in 0..4000 {
            hub.breathe().await;
            if tries() > before {
                break;
            }
        }
    }
    assert!(tries() > 6, "tried {} times", tries());
    assert!(hub.fake.handed_over(space.id));
    assert!(hub.instances(space.id, InstanceState::Ready).is_empty());

    hub.fake.set_move_error_of("take_space", None);
    hub.until("the space to be back on `a`", || async {
        hub.clock.advance(Duration::from_secs(61));
        hub.fake.space_files(space.id).is_some()
    })
    .await;
    let done = ended(&hub, rebuild.id).await;
    let row = done
        .spaces
        .iter()
        .find(|r| r.space.as_str() == "sales")
        .unwrap();
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_eq!(row.phase, None);
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C114(3): a script's move whose activation was stored and whose second
/// write, of the space's backend, failed is finished, never undone: its
/// data stays on the target with the version active there, and the
/// second write is tried again until it is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_whose_activation_was_stored_is_finished_and_never_undone() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.fake.share_moving_with(&b.fake);
    let admin = admin(&hub).await;
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n";
    hub.deploy(
        space.id,
        &[("openseat.toml", project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.fake.write_space_file(space.id, "state.json", "{}");
    hub.refuse_writes(
        ("refuse_moves", "the test refuses it"),
        "UPDATE OF backend",
        "spaces",
        Some("NEW.backend IS NOT OLD.backend"),
        Some("NEW.backend IS DISTINCT FROM OLD.backend"),
    )
    .await;
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["nightly"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move's deployment to end", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        match rows[0].deployment_id {
            Some(id) => hub.deployment(id).await.state.is_terminal(),
            None => false,
        }
    })
    .await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    // The new version is active on `b`, and the data stays with it.
    assert_eq!(
        hub.active_version(space.id).await.backend.as_deref(),
        Some("b")
    );
    assert_eq!(b.fake.space_files(space.id).unwrap()["state.json"], "{}");
    assert_eq!(hub.fake.space_files(space.id), None);
    assert!(!hub.fake.handed_over(space.id));

    hub.allow_writes("refuse_moves", "spaces").await;
    hub.until("the space's record to name `b`", || async {
        hub.clock.advance(Duration::from_secs(61));
        hub.reload(space.id).await.backend.as_deref() == Some("b")
    })
    .await;
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    assert_eq!(b.fake.space_files(space.id).unwrap()["state.json"], "{}");
    assert!(hub.events.last("space.moved").is_some());
}

/// C114(8): the checks of a move are made again under the space's gate,
/// before anything stops: a target closed while the move built there is
/// refused, and the space stays where it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_closed_while_the_move_builds_is_refused_before_anything_stops() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.hold_prepare(true);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move to build on `b`", || async {
        b.prepares_begun() > 0
    })
    .await;
    hub.deployer
        .set_backend_state("b", openseat_exec::set::BackendState::Closed, admin)
        .await
        .unwrap();
    b.hold_prepare(false);
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert!(
        row.reason.as_deref().unwrap_or("").contains("closed"),
        "{row:?}"
    );
    assert!(!hub.fake.calls().iter().any(|c| matches!(
        c,
        Call::SpaceDataEmpty { space: s } | Call::HandOverSpace { space: s } if *s == space.id
    )));
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// [4.3-K] K-15: free space for twice the data is checked before anything
/// stops. The source counts the space's data while it runs; a target
/// without room for the copies ends the move with `storage.no_space`'s
/// words, before any phase is stored or anything of the space stops. With
/// room, it moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_without_room_for_twice_its_data_is_refused_before_anything_stops() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake
        .write_space_file(space.id, "notes.txt", "kept data");
    // Nine bytes need eighteen.
    b.fake.set_room_for_move(Some(17));
    let stops_before = hub
        .fake
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::Stop { .. }))
        .count();
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    let reason = row.reason.as_deref().unwrap_or("");
    assert!(reason.contains("needs 18 bytes"), "{row:?}");
    assert!(reason.contains("the move does not begin"), "{row:?}");
    assert_eq!(phase_of(&hub, rebuild.id).await, None);
    let calls = hub.fake.calls();
    assert!(
        calls
            .iter()
            .any(|c| matches!(c, Call::SpaceDataSize { space: s } if *s == space.id))
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| matches!(c, Call::Stop { .. }))
            .count(),
        stops_before,
        "nothing stopped"
    );
    assert!(!calls.iter().any(|c| matches!(
        c,
        Call::SpaceDataEmpty { space: s } | Call::HandOverSpace { space: s } if *s == space.id
    )));
    assert!(
        b.fake.calls().contains(&Call::RoomForMove { bytes: 9 }),
        "{:?}",
        b.fake.calls()
    );
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;

    // With room for the copies, it moves.
    b.fake.set_room_for_move(Some(18));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
}

/// [4.3-K] A source that cannot count its data (the `systemd` kind) moves
/// without the check of free space, and the log says that the target
/// checks its own room when it takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_that_cannot_count_its_data_moves_without_the_check_and_says_so() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake
        .write_space_file(space.id, "notes.txt", "kept data");
    hub.fake.set_counts_data(false);
    b.fake.set_room_for_move(Some(0));
    let calls_before = hub.fake.calls().len();
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
    assert!(
        !b.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RoomForMove { .. }))
    );
    // The source was asked to count before anything of the space stopped
    // (K17): the check is the first step of the move, not a later one.
    let calls = hub.fake.calls().split_off(calls_before);
    let counted = calls
        .iter()
        .position(|c| matches!(c, Call::SpaceDataSize { space: s } if *s == space.id))
        .expect("the source was asked to count");
    let stopped = calls
        .iter()
        .position(|c| matches!(c, Call::Stop { .. }))
        .expect("the space stopped");
    assert!(counted < stopped, "{calls:?}");
    let lines = hub.log_lines(done.spaces[0].deployment_id.unwrap());
    assert!(
        lines
            .iter()
            .any(|l| l.contains("cannot count the space's data")),
        "{lines:?}"
    );
}

/// [4.3-K] A move onto a backend whose kind has images (the `podman`
/// kind) records that backend and the chosen image together in the new
/// version, and the instances there carry the image; the move back to a
/// backend without images records neither the image nor the old backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_records_the_target_backend_and_its_image_together() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    assert_eq!(hub.active_version(space.id).await.image_id, None);
    let image_id = "e".repeat(64);
    b.fake.set_images(vec![openseat_exec::FoundImage {
        name: "slim".into(),
        reference: "localhost/slim:1".into(),
        id: Some(image_id.clone()),
        platform: Some(openseat_exec::env::Platform {
            os: "debian".into(),
            os_version: "12".into(),
            arch: "x86_64".into(),
            libc: None,
        }),
        state: openseat_types::api::images::ImageState::Usable,
        reason: None,
        examined: true,
        interpreters: openseat_types::config::InterpretersConfig {
            python: ["3.11", "3.12", "3.13"]
                .iter()
                .map(|v| openseat_types::config::Interpreter {
                    version: (*v).into(),
                    path: format!("/usr/bin/python{v}").into(),
                })
                .collect(),
            r: Vec::new(),
            rust: Vec::new(),
            elixir: Vec::new(),
        },
        tools: std::collections::BTreeMap::from([(
            "uv".to_owned(),
            find_uv().parent().unwrap().to_path_buf(),
        )]),
        r_platform: None,
        undecided: false,
        notes: Vec::new(),
        problems: Vec::new(),
    }]);
    hub.fake
        .write_space_file(space.id, "notes.txt", "kept data");
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
    let version = hub.active_version(space.id).await;
    assert_eq!(version.backend.as_deref(), Some("b"));
    assert_eq!(version.image_id.as_deref(), Some(image_id.as_str()));
    let instance = hub.instances(space.id, InstanceState::Ready).pop().unwrap();
    let spec = b
        .fake
        .specs()
        .into_iter()
        .find(|s| s.instance_id == instance)
        .expect("the instance runs on `b`");
    assert_eq!(spec.image.as_deref(), Some(image_id.as_str()));

    // And back to `a`, which has no images.
    let back = RebuildRequest {
        spaces: vec!["sales".parse().unwrap()],
        to_backend: Some("a".into()),
        ..RebuildRequest::default()
    };
    let rebuild = hub
        .deployer
        .start_rebuild(admin, back, &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
    let version = hub.active_version(space.id).await;
    assert_eq!(version.backend.as_deref(), Some("a"));
    assert_eq!(version.image_id, None);
}

/// [4.3-K] An answer of the source's count other than a number (here a
/// refusal of the space's content, as the `podman` kind gives for an
/// entry a move cannot carry) ends the move before anything stops, with
/// the source's words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_count_refused_by_the_source_ends_the_move_before_anything_stops() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake
        .write_space_file(space.id, "notes.txt", "kept data");
    hub.fake.set_move_error_of(
        "space_data_size",
        Some(openseat_exec::error::refused(
            "the measure of the space's data",
            "`fifo` is a socket, a pipe or a device",
        )),
    );
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert!(
        row.reason.as_deref().unwrap_or("").contains("`fifo`"),
        "{row:?}"
    );
    assert_eq!(phase_of(&hub, rebuild.id).await, None);
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C114(8): after a move, a project file that names the backend the space
/// left is told so in one line of the deployment's log; the deployment
/// goes on, on the space's backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_move_a_project_file_naming_the_old_backend_is_told_so() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    let deployed = hub
        .deploy(
            space.id,
            &fastapi_files(&project("sales", "[backend]\nname = \"a\"\n"), MAIN_PY),
        )
        .await;
    assert_eq!(hub.reload(space.id).await.backend.as_deref(), Some("b"));
    let lines = hub.log_lines(deployed.id);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("[backend] name") && l.contains("moved")),
        "{lines:?}"
    );
    assert_moved(&hub, &b, space.id, None).await;
}

/// C114(8), C126: deleting a space whose move holds it, its data with the
/// Hub's user, ends the hold and removes that data. What the source still
/// refuses is said in the answer, and the housekeeping removes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_space_whose_move_cannot_be_undone_yet_ends_the_hold() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    hub.fake.set_move_error_of(
        "take_space",
        Some(Error::new(ErrorCode::InstanceLost, "the fake says no")),
    );
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move's deployment to end", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        match rows[0].deployment_id {
            Some(id) => hub.deployment(id).await.state.is_terminal(),
            None => false,
        }
    })
    .await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert!(hub.fake.handed_over(space.id));
    // `a` still refuses to take: what may lie there is said (C122, C126).
    let said = tokio::time::timeout(
        Duration::from_secs(10),
        hub.deployer.delete_space(space.id, Some(admin)),
    )
    .await
    .expect("the deletion does not wait for the move")
    .unwrap();
    assert_eq!(said.waiting, 1, "{said:?}");
    let message = said.message.unwrap();
    assert!(
        message.contains("its data on `a`: the fake says no")
            && message.contains("openseat admin status"),
        "{message}"
    );
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(!hub.fake.handed_over(space.id), "left in the neutral form");
    assert_eq!(hub.fake.space_files(space.id), None);
    assert_eq!(b.fake.space_files(space.id), None);
    assert_eq!(hub.deployer.remains_warnings().await.len(), 1);
    hub.fake.set_move_error_of("take_space", None);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert!(hub.deployer.remains_warnings().await.is_empty());
}

/// C125(1), C126(7), C132(1): the container-side id of a deleted space
/// whose data on a backend could not be removed is given to no other space
/// while the row of remains for that data is left, and is free again once
/// the housekeeping removed the data and the store ended the row, which
/// releases the id in the same step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_space_s_container_uid_is_held_until_its_leftover_is_gone() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    assert_eq!(
        hub.store
            .allocate_container_uid(space.id, 10_000, 10_000)
            .await
            .unwrap(),
        Some(10_000)
    );
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    hub.fake.set_move_error_of(
        "take_space",
        Some(Error::new(ErrorCode::InstanceLost, "the fake says no")),
    );
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move's deployment to end", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        match rows[0].deployment_id {
            Some(id) => hub.deployment(id).await.state.is_terminal(),
            None => false,
        }
    })
    .await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    let said = hub
        .deployer
        .delete_space(space.id, Some(admin))
        .await
        .unwrap();
    assert_eq!(said.waiting, 1, "{said:?}");
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    // A row of remains names the data: the id is still read, and given to
    // nobody.
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].backend.as_deref(), Some("a"));
    let held = hub.store.container_uids().await.unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!((held[0].uid, held[0].releasing), (10_000, true));
    let next = hub.space("orders").await;
    assert_eq!(
        hub.store
            .allocate_container_uid(next.id, 10_000, 10_000)
            .await
            .unwrap(),
        None
    );
    // A pass that still cannot remove it keeps both the row and the id.
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 0, "{report:?}");
    assert_eq!(hub.store.remains_of(space.id).await.unwrap().len(), 1);
    assert_eq!(hub.store.container_uids().await.unwrap().len(), 1);
    // The housekeeping removes it: the row ends and the id is free again.
    hub.fake.set_move_error_of("take_space", None);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(hub.store.container_uids().await.unwrap(), Vec::new());
    assert_eq!(
        hub.store
            .allocate_container_uid(next.id, 10_000, 10_000)
            .await
            .unwrap(),
        Some(10_000)
    );
}

/// C125(1), C126(6), C126(7), C132(1): the row of remains a move left on
/// its source for a space that lives on ends once the data there is gone,
/// and the space keeps its container-side id: the store releases an id
/// only for a space that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_living_space_keeps_its_container_uid_when_its_move_remains_are_removed() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    assert_eq!(
        hub.store
            .allocate_container_uid(space.id, 10_000, 10_000)
            .await
            .unwrap(),
        Some(10_000)
    );
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    let old = hub.active_version(space.id).await;
    hub.fake.set_remove_space_error(Some(Error::new(
        ErrorCode::InstanceLost,
        "the helper of `a` does not answer",
    )));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    assert_eq!(hub.store.remains_of(space.id).await.unwrap().len(), 1);
    hub.fake.set_remove_space_error(None);
    hub.store.delete_version(old.id, hub.now()).await.unwrap();
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert!(
        !report.errors.iter().any(|e| e.contains("container-side")),
        "{report:?}"
    );
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    // The id stays the space's, in use, and is given to nobody else.
    let held = hub.store.container_uids().await.unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(
        (held[0].space, held[0].uid, held[0].releasing),
        (space.id, 10_000, false)
    );
    assert_eq!(
        hub.store.container_uid(space.id).await.unwrap(),
        Some(10_000)
    );
    let next = hub.space("orders").await;
    assert_eq!(
        hub.store
            .allocate_container_uid(next.id, 10_000, 10_000)
            .await
            .unwrap(),
        None
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
}

/// C114(6): a protection still undecided on the source counts as present:
/// a move to a backend that lacks it is `backend.weaker`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protection_still_pending_on_the_source_counts_as_present() {
    let Moving {
        hub,
        b,
        admin,
        space: _,
    } = moving().await;
    hub.fake.set_protection(
        Protection::PeerIsolation,
        Established::pending("not probed yet"),
        Established::pending("not probed yet"),
    );
    b.fake.set_protection(
        Protection::PeerIsolation,
        Established::missing("not on b"),
        Established::missing("not on b"),
    );
    let refused = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendWeaker, "{refused:?}");
    assert_eq!(
        refused.detail.unwrap()["lost"],
        serde_json::json!(["peer_isolation"])
    );
}

/// [R9] A space with jobs counts the runs' column: a move to a backend
/// that lacks a protection for runs only, which the source has, is
/// `backend.weaker`. Mutation caught: the runs' column left out of the
/// comparison.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_with_jobs_counts_the_runs_column_of_a_move() {
    let Moving {
        hub,
        b,
        admin,
        space: _,
    } = moving().await;
    hub.deployer.start_runner();
    let job = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    hub.deploy(
        job.id,
        &[
            (
                "openseat.toml",
                "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n",
            ),
            ("main.sh", "echo hello\n"),
        ],
    )
    .await;
    b.fake.set_protection_for(
        Protection::FsIsolation,
        openseat_exec::Work::Runs,
        Established::missing("not for runs on b"),
    );
    let refused = hub
        .deployer
        .start_rebuild(admin, to_b(&["nightly"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendWeaker, "{refused:?}");
    assert_eq!(
        refused.detail.unwrap()["lost"],
        serde_json::json!(["fs_isolation"])
    );
}

/// [4.1-E] The refusals of a move, before anything stops: a weaker
/// target (`backend.weaker`, unless allowed), a closed, a stopped or a
/// missing one, one that does not admit the owner, the same backend, and
/// a kind that does not move.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_is_refused_before_anything_stops() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    let refuse = |request: RebuildRequest| {
        let deployer = hub.deployer.clone();
        async move {
            deployer
                .start_rebuild(admin, request, &|_| true, &|_| true, &|_| true)
                .await
                .unwrap_err()
        }
    };

    // Weaker: `a` isolates peers, `b` does not.
    let mut weaker = Capabilities::uniform(
        "fake",
        &Established::Derived {
            from: "the fake".into(),
        },
    );
    for report in &mut weaker.protections {
        if report.protection == Protection::PeerIsolation {
            report.instances = Established::missing("not on b");
        }
    }
    b.fake.set_capabilities(weaker);
    let refused = refuse(to_b(&["sales"])).await;
    assert_eq!(refused.code, ErrorCode::BackendWeaker);
    let detail = refused.detail.clone().unwrap();
    assert_eq!(detail["backend"], "b");
    assert_eq!(detail["from"], "a");
    assert_eq!(detail["lost"], serde_json::json!(["peer_isolation"]));
    assert!(
        refused.message.contains("--allow-weaker"),
        "{}",
        refused.message
    );

    // A kind that does not move: `request.invalid`.
    b.fake.set_moves(false);
    let refused = refuse(RebuildRequest {
        allow_weaker: true,
        ..to_b(&["sales"])
    })
    .await;
    assert_eq!(refused.code, ErrorCode::RequestInvalid);
    assert!(
        refused
            .message
            .contains("moves need a kind that supports them"),
        "{}",
        refused.message
    );
    b.fake.set_moves(true);

    // The same backend, and `allow_weaker` alone.
    let refused = refuse(RebuildRequest {
        to_backend: Some("a".into()),
        ..to_b(&["sales"])
    })
    .await;
    assert_eq!(refused.code, ErrorCode::RequestInvalid);
    let refused = refuse(RebuildRequest {
        allow_weaker: true,
        to_backend: None,
        ..to_b(&["sales"])
    })
    .await;
    assert_eq!(refused.code, ErrorCode::RequestInvalid);
    // A backend this Hub does not have.
    let refused = refuse(RebuildRequest {
        to_backend: Some("c".into()),
        ..to_b(&["sales"])
    })
    .await;
    assert_eq!(refused.code, ErrorCode::BackendUnknown);

    // Closed, then stopped.
    hub.deployer
        .set_backend_state("b", openseat_exec::set::BackendState::Closed, admin)
        .await
        .unwrap();
    let refused = refuse(RebuildRequest {
        allow_weaker: true,
        ..to_b(&["sales"])
    })
    .await;
    assert_eq!(refused.code, ErrorCode::BackendClosed);
    hub.deployer
        .set_backend_state("b", openseat_exec::set::BackendState::Stopped, admin)
        .await
        .unwrap();
    let refused = refuse(RebuildRequest {
        allow_weaker: true,
        ..to_b(&["sales"])
    })
    .await;
    assert_eq!(refused.code, ErrorCode::BackendStopped);
    hub.deployer
        .set_backend_state("b", openseat_exec::set::BackendState::Open, admin)
        .await
        .unwrap();

    // Nothing was stored, stopped, or asked of a move.
    assert!(hub.store.running_rebuild().await.unwrap().is_none());
    assert!(!hub.fake.calls().iter().any(|c| matches!(
        c,
        Call::HandOverSpace { .. } | Call::TakeSpace { .. }
    ) || matches!(c, Call::SpaceDataEmpty { space: s } if *s == space.id)));
    serves_on(&hub, space.id, &hub.fake).await;

    // Allowed to be weaker, it moves.
    let rebuild = hub
        .deployer
        .start_rebuild(
            admin,
            RebuildRequest {
                allow_weaker: true,
                ..to_b(&["sales"])
            },
            &|_| true,
            &|_| true,
            &|_| true,
        )
        .await
        .unwrap();
    assert!(rebuild.allow_weaker);
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    assert_moved(&hub, &b, space.id, None).await;
}

/// [4.1-E] A move to a backend whose `publishers` do not admit the
/// space's owner is refused, administrator or not (C29).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_to_a_backend_that_does_not_admit_the_owner_is_refused() {
    let mut config = config();
    config
        .publishers
        .insert("b".into(), vec!["gpu-users".into()]);
    let (hub, b) = Hub::with_backends_a_and_b_and(config).await;
    hub.fake.share_moving_with(&b.fake);
    let admin = admin(&hub).await;
    // The administrator may publish there; the owner may not.
    hub.group("gpu-users", &[admin]).await;
    let space = hub.space("sales").await;
    hub.deploy(space.id, &fastapi_files(&project("sales", ""), MAIN_PY))
        .await;
    let refused = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendNotAllowed);
    assert!(refused.message.contains("`alice`"), "{}", refused.message);
    assert_eq!(hub.reload(space.id).await.backend.as_deref(), Some("a"));
}

/// [4.1-E] A script's runs and its move, as C114(7) amends it: a run
/// going when the move stops the space is waited for, not cancelled; a run
/// queued before the move, and one asked for during it, start after it on
/// the target, with the version active there, which their records name.
/// The outputs, schedule and mail settings stay as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moving_scripts_runs_wait_and_run_after_it_on_the_target() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.fake.share_moving_with(&b.fake);
    let admin = admin(&hub).await;
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n\n\
                   [job]\nschedule = \"0 6 * * *\"\nconcurrency = \"queue\"\n";
    hub.deploy(
        space.id,
        &[("openseat.toml", project), ("main.sh", "echo hello\n")],
    )
    .await;
    // One run, and the output it made, if any.
    let first = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the first run to end", || async {
        for _ in 0..2 {
            hub.clock.advance(Duration::from_millis(500));
        }
        hub.deployer
            .run(first.id)
            .await
            .unwrap()
            .state
            .is_terminal()
    })
    .await;
    let output = hub.store.current_output(space.id, "").await.unwrap();
    let mail = SpaceMail {
        space_id: space.id,
        variant: String::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        on_success: vec!["owner".into()],
        on_failure: vec!["owner".into()],
        set_by: Some(hub.user),
    };
    hub.store.put_mail_settings(&mail, 0).await.unwrap();
    hub.fake.write_space_file(space.id, "state.json", "{}");
    let before = hub.reload(space.id).await;
    b.fake
        .set_run_behaviour(openseat_exec::fake::RunBehaviour::succeeds(&[(
            "index.html",
            "<p>fake</p>",
        )]));

    // A run that does not end holds up the next, which is queued.
    hub.fake
        .set_run_behaviour(openseat_exec::fake::RunBehaviour::Hangs);
    let going = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to start", || async {
        hub.deployer.run(going.id).await.unwrap().state == RunState::Running
    })
    .await;
    let queued = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(queued.state, RunState::Queued);

    b.fake.pause_move_operation("take_space", space.id, true);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["nightly"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    // The move waits for the run that is going, which it does not cancel.
    hub.until("the move to drain", || async {
        phase_of(&hub, rebuild.id).await.as_deref() == Some(DRAINING)
    })
    .await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert_eq!(
        hub.deployer.run(going.id).await.unwrap().state,
        RunState::Running
    );
    // Its processes end of themselves.
    assert!(
        hub.fake
            .end_run(going.id, openseat_types::spec::RunEnd::Success, Some(0))
    );
    hub.until("the going run to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.deployer
            .run(going.id)
            .await
            .unwrap()
            .state
            .is_terminal()
    })
    .await;
    assert_ne!(
        hub.deployer.run(going.id).await.unwrap().state,
        RunState::Cancelled
    );
    hub.until("the move to wait in `take`", || async {
        b.fake.waits_in("take_space", space.id)
    })
    .await;
    // A run asked for during the move waits, as the queued one does.
    let during = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    for _ in 0..20 {
        hub.breathe().await;
    }
    for run in [queued.id, during.id] {
        assert_eq!(hub.deployer.run(run).await.unwrap().state, RunState::Queued);
    }
    b.fake.pause_move_operation("take_space", space.id, false);
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    let active = hub.active_version(space.id).await;
    assert_eq!(active.backend.as_deref(), Some("b"));
    for run in [queued.id, during.id] {
        hub.until("the run to end", || async {
            hub.clock.advance(Duration::from_millis(500));
            hub.deployer.run(run).await.unwrap().state.is_terminal()
        })
        .await;
        let ran = hub.deployer.run(run).await.unwrap();
        assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
        assert_eq!(ran.version_id, active.id);
        assert_eq!(ran.version_number, active.number);
    }
    assert!(
        b.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::StartRun { .. }))
    );
    let after = hub.reload(space.id).await;
    assert_eq!(after.backend.as_deref(), Some("b"));
    if let Some(output) = &output {
        assert!(hub.store.output(output.id).await.unwrap().is_some());
    }
    assert_eq!(after.settings.job, before.settings.job);
    assert_eq!(
        hub.store
            .mail_settings(space.id)
            .await
            .unwrap()
            .unwrap()
            .on_success,
        mail.on_success
    );
    assert_eq!(b.fake.space_files(space.id).unwrap()["state.json"], "{}");
}

/// C119 (A1): a hand-over cut off part-way, its tree in the neutral place
/// with its top not given yet, which no backend takes. The undo asks for
/// the hand-over again, which finishes it, and only then has the source
/// take the data back: whole, on the source only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_over_cut_off_part_way_is_finished_before_the_undo() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.cut_hand_over(space.id);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_eq!(row.phase, None);
    assert!(!hub.fake.half_handed_over(space.id));
    // C122 (E5): the repeat comes first, then the take; the take-back's
    // second hand-over is not what finished it.
    assert_eq!(
        data_calls(&hub.fake, space.id),
        ["empty", "hand_over", "hand_over", "take"],
        "asked again once, then taken back"
    );
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C122 (E5): a first hand-over refused at its last check, after its
/// walk, which the helper answers `failed` (C121(6)), as the fake does
/// (C126(11)): the undo asks for the hand-over again, which finishes it,
/// and only then does the source take the data back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_hand_over_refused_after_its_walk_is_finished_before_the_undo() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.refuse_hand_over_at_the_end(space.id);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_eq!(row.phase, None);
    assert!(!hub.fake.half_handed_over(space.id));
    assert_eq!(
        data_calls(&hub.fake, space.id),
        ["empty", "hand_over", "hand_over", "take"]
    );
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C144, found by the first real run of MOVE: an entry the move's rules
/// refuse (a pipe) makes the source refuse its hand-over before anything
/// changes. The helper's take, which confirms data in place by walking it,
/// refuses the same entry, and so does the hand-over the take asks for.
/// The undo ends: the source's data directory is there and not empty, so
/// the data never left it. Before, the undo was tried again without end
/// and the space stayed stopped. The phase is not left at `given_back`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_over_refused_by_the_rules_ends_its_undo_with_the_data_in_place() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.set_unmovable(space.id, Some("a-pipe"));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_eq!(row.phase, None);
    assert!(
        row.reason.as_deref().is_some_and(|r| r.contains("a-pipe")),
        "{row:?}"
    );
    assert_eq!(
        data_calls(&hub.fake, space.id),
        [
            "empty",
            "hand_over",
            "hand_over",
            "take",
            "hand_over",
            "empty"
        ]
    );
    hub.fake.set_unmovable(space.id, None);
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C122 (E5): a take cut off after its rename, its tree in the target's
/// data directory with the mark `taking`: the undo asks for the take
/// again, which finishes it, and only then has the target hand the data
/// back; the source takes it: whole, on the source only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_cut_off_after_its_rename_is_finished_before_the_undo() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.cut_take(space.id);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_eq!(row.phase, None);
    assert!(!b.fake.half_taken(space.id));
    assert_eq!(
        data_calls(&b.fake, space.id),
        ["take", "take", "hand_over"],
        "the take asked again, then given back"
    );
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C122(3): `busy` after the drain, from the check that the directory is
/// empty, the hand-over and the take, is asked again with a rebuild's
/// pauses; the move goes on and ends on the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_on_the_way_forward_is_asked_again_and_the_move_ends_on_the_target() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.busy_times("space_data_empty", space.id, 2);
    hub.fake.busy_times("hand_over_space", space.id, 1);
    b.fake.busy_times("take_space", space.id, 1);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended_in_time(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
    assert_eq!(
        data_calls(&hub.fake, space.id),
        ["empty", "empty", "empty", "hand_over", "hand_over"]
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
}

/// C122(2), C122(4): a move under way holds its space, and `admin status`
/// names it from that moment, with since when. A deletion that does not
/// get the space's gate in time changes nothing: the move's deployment is
/// not cancelled, and the move ends on the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_that_gives_up_leaves_the_moves_deployment_going() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake
        .pause_move_operation("hand_over_space", space.id, true);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the hand-over to wait", || async {
        hub.fake.waits_in("hand_over_space", space.id)
    })
    .await;
    let held = hub.deployer.held_moves();
    assert_eq!(held.len(), 1, "{held:?}");
    // Since when is the time stored with the move's first phase (C126(10)).
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    let since = openseat_types::api::Timestamp::from_millis(rows[0].held_since.unwrap());
    assert!(
        held[0].contains("`sales`")
            && held[0].contains("from `a` to `b`")
            && held[0].contains(&format!("stopped since {since}"))
            && held[0].contains("its step is under way"),
        "{held:?}"
    );
    let deleting = {
        let deployer = hub.deployer.clone();
        let id = space.id;
        tokio::spawn(async move { deployer.delete_space(id, Some(admin)).await })
    };
    for _ in 0..20 {
        hub.breathe().await;
    }
    hub.until("the deletion to give up", || async {
        hub.clock.advance(Duration::from_secs(61));
        deleting.is_finished()
    })
    .await;
    let refused = deleting.await.unwrap().unwrap_err();
    assert_eq!(refused.code, ErrorCode::DeployInProgress, "{refused:?}");
    assert!(hub.store.space(space.id).await.unwrap().is_some());
    hub.fake
        .pause_move_operation("hand_over_space", space.id, false);
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
    assert!(hub.deployer.held_moves().is_empty());
}

/// C122(2), C126(8), C126(11): a deletion while the move's deployment
/// still builds on the target waits for the space's gate, which a change
/// of the space holds here. Until the gate is given the move's deployment
/// is not cancelled and still runs; then the deletion takes the gate,
/// cancels it, and the space and its data go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_while_a_move_builds_takes_the_gate_and_then_cancels_it() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.hold_prepare(true);
    let begun = b.prepares_begun();
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the target to build", || async {
        b.prepares_begun() > begun
    })
    .await;
    hub.until("the move's deployment to be recorded", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        rows[0].deployment_id.is_some()
    })
    .await;
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    let building = rows[0].deployment_id.unwrap();
    // A change of the space holds its gate: its new instance does not
    // become ready until let go.
    hub.fake.hold_probes_of("/openapi.json", true);
    let change = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "t", false)
        .await
        .unwrap();
    hub.until("the change to hold the gate", || async {
        hub.store.change(change.id).await.unwrap().unwrap().state
            == openseat_store::model::ChangeState::Applying
    })
    .await;
    let deleting = {
        let deployer = hub.deployer.clone();
        let id = space.id;
        tokio::spawn(async move { deployer.delete_space(id, Some(admin)).await })
    };
    for _ in 0..50 {
        hub.breathe().await;
    }
    assert!(!deleting.is_finished(), "the deletion waits for the gate");
    let still = hub.deployment(building).await;
    assert!(
        !still.state.is_terminal(),
        "cancelled before the gate: {still:?}"
    );
    assert!(hub.store.space(space.id).await.unwrap().is_some());
    // The gate is given: the deletion takes it, and only then cancels.
    hub.fake.hold_probes_of("/openapi.json", false);
    let deleted = tokio::time::timeout(Duration::from_secs(20), deleting)
        .await
        .expect("the deletion waits for no build")
        .unwrap()
        .unwrap();
    assert_eq!(deleted.waiting, 0, "{deleted:?}");
    b.hold_prepare(false);
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert_eq!(hub.fake.space_files(space.id), None);
    assert!(!hub.fake.handed_over(space.id));
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    let _ = ended(&hub, rebuild.id).await;
}

/// C126(11): a deletion while the move builds, with the source's helper
/// silent, is done: the space goes, and a row of remains names its data on
/// the source. A second deployer on the same store finds the row, names it
/// with the time of the deletion, and removes the data once the source
/// answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_while_a_move_builds_with_its_source_silent_leaves_a_row_a_new_deployer_finds() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.hold_prepare(true);
    let begun = b.prepares_begun();
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the target to build", || async {
        b.prepares_begun() > begun
    })
    .await;
    let silent = || Error::new(ErrorCode::InstanceLost, "openseat-helper does not answer");
    hub.fake.set_move_error_of("take_space", Some(silent()));
    hub.fake.set_remove_space_error(Some(silent()));
    let deleted_at = hub.now();
    let deleted = tokio::time::timeout(
        Duration::from_secs(20),
        hub.deployer.delete_space(space.id, Some(admin)),
    )
    .await
    .expect("the deletion waits for no build")
    .unwrap();
    b.hold_prepare(false);
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    let message = deleted.message.unwrap();
    assert!(
        message.contains("its data on `a`: openseat-helper does not answer"),
        "{message}"
    );
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.fake.space_files(space.id).is_some(), "still on `a`");
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].backend.as_deref(), Some("a"));
    assert_eq!((rows[0].since, rows[0].tries), (deleted_at, 1));
    let _ = ended(&hub, rebuild.id).await;

    // A new deployer, an hour later.
    hub.clock.advance(Duration::from_secs(3600));
    let next = Hub::on_a_and_b(hub.host.clone(), config(), &b);
    let named = next.deployer.remains_warnings().await;
    assert_eq!(named.len(), 1, "{named:?}");
    let since = openseat_types::api::Timestamp::from_millis(deleted_at).to_string();
    assert!(
        named[0].contains("`sales`")
            && named[0].contains("its data on `a`")
            && named[0].contains(&format!("since {since}"))
            && named[0].contains("openseat-helper does not answer"),
        "{named:?}"
    );
    hub.fake.set_move_error_of("take_space", None);
    hub.fake.set_remove_space_error(None);
    let report = next.deployer.run_once(next.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert_eq!(hub.fake.space_files(space.id), None);
    assert!(next.deployer.remains_warnings().await.is_empty());
}

/// C126(11): a deletion cut off after its store step, while it removes the
/// space's data, is finished by a new deployer on the same store: its start
/// works on the rows of remains, removes what they name, and deletes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_cut_off_after_its_store_step_is_finished_by_a_new_deployer() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    // The removal of its data waits, as a Hub that stops right there.
    hub.fake.pause_move_operation("take_space", space.id, true);
    let deleting = {
        let deployer = hub.deployer.clone();
        let id = space.id;
        tokio::spawn(async move { deployer.delete_space(id, Some(admin)).await })
    };
    hub.until("the removal to wait", || async {
        hub.fake.waits_in("take_space", space.id)
    })
    .await;
    // The store step is done: the space is gone, the event is written, and
    // a row names its data.
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert_eq!(
        hub.store
            .list_events(Some(space.id), None, 10)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == "space.deleted")
            .count(),
        1
    );
    let owed = hub.store.remains_of(space.id).await.unwrap();
    assert!(
        owed.iter().any(|r| r.backend.as_deref() == Some("a")),
        "{owed:#?}"
    );
    deleting.abort();
    let _ = deleting.await;
    hub.fake.pause_move_operation("take_space", space.id, false);
    assert!(hub.fake.space_files(space.id).is_some());

    let next = Hub::on_a_and_b(hub.host.clone(), config(), &b);
    next.deployer.resume_rebuild().await.unwrap();
    next.until("the rows of remains to be worked off", || async {
        next.store.remains_of(space.id).await.unwrap().is_empty()
    })
    .await;
    assert_eq!(hub.fake.space_files(space.id), None);
    assert!(!hub.fake.handed_over(space.id));
}

/// C126(8), C126(11): a store error at each read a deletion makes before
/// its store step refuses it, and the space is whole: its rows, its data,
/// its instance, and no row of remains. The table `deployments` is no
/// longer read before the store step (C131(6)): without it, the store
/// step itself fails, and the space is whole all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_error_at_each_read_before_the_store_step_leaves_the_space_whole() {
    let Moving {
        hub, admin, space, ..
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.until("one ready instance", || async {
        !hub.instances(space.id, InstanceState::Ready).is_empty()
    })
    .await;
    for table in ["rebuilds", "environments", "deployments", "runs", "remains"] {
        hub.on_the_database(&format!("ALTER TABLE {table} RENAME TO {table}_away"))
            .await;
        let refused = hub.deployer.delete_space(space.id, Some(admin)).await;
        hub.on_the_database(&format!("ALTER TABLE {table}_away RENAME TO {table}"))
            .await;
        assert!(refused.is_err(), "{table}: {refused:?}");
        assert!(
            hub.store.space(space.id).await.unwrap().is_some(),
            "{table}"
        );
        assert!(hub.fake.space_files(space.id).is_some(), "{table}");
        assert!(
            !hub.instances(space.id, InstanceState::Ready).is_empty(),
            "{table}"
        );
        assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
        assert!(hub.events.kinds("space.deleted").is_empty(), "{table}");
    }
    hub.deployer
        .delete_space(space.id, Some(admin))
        .await
        .unwrap();
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert_eq!(hub.fake.space_files(space.id), None);
}

/// C126(2), C126(5): a deletion whose removal of the space's data
/// directory fails is done all the same: the space is gone, the answer
/// says what waits and that `openseat admin status` names it, a second
/// deletion finds no space, and the housekeeping removes the data once
/// the backend answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_that_cannot_remove_the_data_directory_says_so_and_the_housekeeping_removes_it()
{
    let Moving {
        hub, admin, space, ..
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.set_remove_space_error(Some(Error::new(
        ErrorCode::InstanceLost,
        "openseat-helper does not answer",
    )));
    let deleted = hub
        .deployer
        .delete_space(space.id, Some(admin))
        .await
        .unwrap();
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    let message = deleted.message.unwrap();
    assert!(
        message.contains("1 thing(s)")
            && message.contains("its data on `a`: openseat-helper does not answer")
            && message.contains("`openseat admin status` names them"),
        "{message}"
    );
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.fake.space_files(space.id).is_some());
    assert_eq!(hub.events.kinds("space.deleted").len(), 1);
    let again = hub
        .deployer
        .delete_space(space.id, Some(admin))
        .await
        .unwrap_err();
    assert_eq!(again.code, ErrorCode::RequestNotFound, "{again:?}");
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 0, "{report:?}");
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("its data on `a`") && e.contains("does not answer")),
        "{report:?}"
    );
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows[0].tries, 2, "{rows:#?}");
    hub.fake.set_remove_space_error(None);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert_eq!(hub.fake.space_files(space.id), None);
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
}

/// Deletes the space while time passes for the pauses of its tries.
async fn delete_as_time_passes(
    hub: &Hub,
    space: SpaceId,
    by: UserId,
) -> openseat_types::error::Result<openseat_deploy::Deleted> {
    // Time passes only once the deletion has made its first try: on a slow
    // database the clock would otherwise run past the deletion's whole time
    // before it.
    let deleting = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.delete_space(space, Some(by)).await })
    };
    hub.until("the deletion to end", || async {
        if removals(&hub.fake, space) > 0 {
            hub.clock.advance(Duration::from_secs(2));
        }
        deleting.is_finished()
    })
    .await;
    deleting.await.unwrap()
}

fn removals(fake: &FakeBackend, space: SpaceId) -> usize {
    fake.calls()
        .iter()
        .filter(|c| matches!(c, Call::RemoveSpace { space: s } if *s == space))
        .count()
}

/// C124(8): a deletion whose removal of the data directory answers
/// `busy` (a unit of the space still settling after its stop) asks again,
/// and the space and its data go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_asks_again_while_the_backend_is_busy() {
    let Moving {
        hub, admin, space, ..
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.busy_times("remove_space", space.id, 1);
    let deleted = delete_as_time_passes(&hub, space.id, admin).await.unwrap();
    assert_eq!(deleted.waiting, 0, "{deleted:?}");
    assert_eq!(removals(&hub.fake, space.id), 2);
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert_eq!(hub.fake.space_files(space.id), None);
}

/// C124(8), C126(4): a removal that stays `busy` is asked again for a
/// while, then left to the housekeeping: the space is gone, its data is
/// named by a row with what the backend said, and the next pass, once the
/// backend answers, removes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_whose_backend_stays_busy_says_what_waits() {
    let Moving {
        hub, admin, space, ..
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.busy_times("remove_space", space.id, 1000);
    let deleted = delete_as_time_passes(&hub, space.id, admin).await.unwrap();
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    assert!(
        deleted
            .message
            .as_deref()
            .is_some_and(|m| m.contains("its data on `a`") && m.contains("still stopping")),
        "{deleted:?}"
    );
    assert!(removals(&hub.fake, space.id) > 2, "asked again");
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.fake.space_files(space.id).is_some());
    hub.fake.busy_times("remove_space", space.id, 0);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert_eq!(hub.fake.space_files(space.id), None);
}

/// C126: a deleted space's data that a deletion could not remove, with
/// the Hub's user and on a stopped backend, is named by rows of remains
/// written with the deletion: the answer says so, `admin status` names
/// each row, and the housekeeping tries again until all is gone. The
/// move's task, woken while the deletion works on the rows, ends its row
/// of the rebuild as deleted and neither loses nor overwrites a row of
/// remains (C126(11)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_spaces_data_that_cannot_be_removed_yet_is_said_and_tried_again() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    hub.fake.set_move_error_of(
        "take_space",
        Some(Error::new(ErrorCode::InstanceLost, "the fake says no")),
    );
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move's deployment to end, its undo stuck", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        rows[0].phase.as_deref() == Some(GIVEN_BACK)
            && match rows[0].deployment_id {
                Some(id) => hub.deployment(id).await.state.is_terminal(),
                None => false,
            }
            // The rebuild's turn gave it to the move's task, which waits.
            && hub
                .deployer
                .held_moves()
                .iter()
                .any(|l| l.contains("tried 1 time(s)"))
    })
    .await;
    // The source is stopped, and the target's helper does not answer.
    hub.fake.set_move_error_of("take_space", None);
    hub.deployer
        .set_backend_state("a", openseat_exec::set::BackendState::Stopped, admin)
        .await
        .unwrap();
    let down = || Error::new(ErrorCode::InstanceLost, "the helper of `b` does not answer");
    b.fake.set_move_error_of("take_space", Some(down()));
    // The deletion's work on the rows waits on `b`, while the move's task
    // is woken.
    b.fake.pause_move_operation("take_space", space.id, true);
    let deleting = {
        let deployer = hub.deployer.clone();
        let id = space.id;
        tokio::spawn(async move { deployer.delete_space(id, Some(admin)).await })
    };
    hub.until("the removal on `b` to wait", || async {
        b.fake.waits_in("take_space", space.id)
    })
    .await;
    let owed = hub.store.remains_of(space.id).await.unwrap();
    let takes = data_calls(&hub.fake, space.id).len();
    for _ in 0..5 {
        hub.clock.advance(Duration::from_secs(61));
        for _ in 0..5 {
            hub.breathe().await;
        }
    }
    // The move's task woke, found the space deleted, and ended its tries:
    // it took nothing, and the rows are as the deletion wrote them.
    assert_eq!(data_calls(&hub.fake, space.id).len(), takes);
    assert_eq!(hub.store.remains_of(space.id).await.unwrap(), owed);
    assert!(hub.deployer.held_moves().is_empty());
    b.fake.pause_move_operation("take_space", space.id, false);
    let deleted = deleting.await.unwrap().unwrap();
    assert_eq!(deleted.waiting, 2, "{deleted:?}");
    let message = deleted.message.unwrap();
    assert!(
        message.contains("its data on `a`")
            && message.contains("its data on `b`: the helper of `b` does not answer"),
        "{message}"
    );
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.fake.handed_over(space.id), "still with the Hub's user");
    let named = hub.deployer.remains_warnings().await;
    assert_eq!(named.len(), 2, "{named:?}");
    assert!(
        named
            .iter()
            .all(|l| l.contains("`sales`") && l.contains("tried 1 time(s)")),
        "{named:?}"
    );
    // A second deletion finds no space.
    let again = hub
        .deployer
        .delete_space(space.id, Some(admin))
        .await
        .unwrap_err();
    assert_eq!(again.code, ErrorCode::RequestNotFound, "{again:?}");
    // The housekeeping tries again; the target answers now, and takes it.
    b.fake.set_move_error_of("take_space", None);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert!(!hub.fake.handed_over(space.id));
    assert_eq!(b.fake.space_files(space.id), None);
    // The source is opened again: nothing of the space is left there.
    hub.deployer
        .set_backend_state("a", openseat_exec::set::BackendState::Open, admin)
        .await
        .unwrap();
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert!(hub.deployer.remains_warnings().await.is_empty());
    assert_eq!(hub.fake.space_files(space.id), None);
}

/// C126(9): `busy` on the preparation of the destination is asked again,
/// and the move ends on the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_on_the_preparation_of_the_destination_is_asked_again() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    b.fake.busy_times("prepare_space", space.id, 2);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended_in_time(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
    assert!(
        b.fake
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::PrepareSpace { space: s } if *s == space.id))
            .count()
            >= 3
    );
    // C160(1): each refusal of the preparation that the move asked for
    // passed what the backend lets a move's refusal say.
    assert_eq!(
        b.fake.move_refusals(),
        vec![("the preparation of the space's data".to_owned(), space.id); 2]
    );
    assert_moved(&hub, &b, space.id, None).await;
}

/// C126(9): each `busy` on the way forward is the move's last error, which
/// `admin status` shows; a cancel during the asking again ends it, and the
/// move is undone: the space is back on its source with its data.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_while_busy_is_asked_again_undoes_the_move() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.busy_times("space_data_empty", space.id, 1000);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    // Shown in `admin status`, and kept in the move's row.
    hub.until("the busy answer to be shown and stored", || async {
        let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        hub.deployer
            .held_moves()
            .iter()
            .any(|l| l.contains("the check that the data directory is empty answered busy"))
            && rows[0]
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("answered busy"))
    })
    .await;
    let held = hub.deployer.held_moves();
    assert!(
        held[0].contains("still stopping") && held[0].contains("tried 1 time(s)"),
        "{held:?}"
    );
    let (_, rows) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
    hub.fake.busy_times("space_data_empty", space.id, 0);
    hub.deployer
        .cancel_deployment(rows[0].deployment_id.unwrap())
        .await
        .unwrap();
    let done = ended_in_time(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
}

/// C126(9), C126(6): `busy` on the way forward is asked again for five
/// minutes, then the move is undone and its space let go; the rebuild
/// does not wait longer for it. The target's helper does not answer
/// whether its directory is empty: a row of remains names it, and the
/// housekeeping removes it, as nothing of the space names the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_on_the_way_forward_for_five_minutes_undoes_the_move_and_names_what_it_left() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.busy_times("space_data_empty", space.id, 100_000);
    let silent = || Error::new(ErrorCode::InstanceLost, "the helper of `b` does not answer");
    b.fake.set_move_error_of("space_data_empty", Some(silent()));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended_in_time(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert!(
        row.reason
            .as_deref()
            .is_some_and(|r| r.contains("undone") && r.contains("still stopping")),
        "{row:?}"
    );
    assert!(hub.deployer.held_moves().is_empty());
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].backend.as_deref(), Some("b"));
    assert!(
        rows[0]
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("does not answer")),
        "{rows:#?}"
    );
    hub.fake.busy_times("space_data_empty", space.id, 0);
    b.fake.set_move_error_of("space_data_empty", None);
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(hub.fake.space_files(space.id).unwrap()["notes.txt"], "kept");
}

/// C126(6), from the side of the data the space uses: what a finished
/// move could not remove on its source is named by a row, and the
/// housekeeping leaves it while a version of the space names the source.
/// Once none does, it is removed there, and the space's data on its
/// target is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_move_left_on_its_source_waits_until_nothing_names_the_source() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    let old = hub.active_version(space.id).await;
    hub.fake.set_remove_space_error(Some(Error::new(
        ErrorCode::InstanceLost,
        "the helper of `a` does not answer",
    )));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!((rows[0].backend.as_deref(), rows[0].tries), (Some("a"), 1));
    hub.fake.set_remove_space_error(None);
    let removed_before = removals(&hub.fake, space.id);
    // The old version is on `a`: the row waits, and nothing is removed.
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 0, "{report:?}");
    assert_eq!(removals(&hub.fake, space.id), removed_before);
    assert_eq!(hub.store.remains_of(space.id).await.unwrap().len(), 1);
    // The old version goes: the row's data is removed, and only there.
    hub.store.delete_version(old.id, hub.now()).await.unwrap();
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 1, "{report:?}");
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(removals(&hub.fake, space.id), removed_before + 1);
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
}

/// C131(3), from the side of the row: a row of remains for the space's
/// data on `b`, from an earlier move, is left alone while a move of the
/// space to `b` builds; each look at it is noted. Before the move stops the
/// space, it removes what the earlier move left on `b` and deletes the
/// row: the stale file is never taken for the space's data. The row of the
/// source the move wrote with its first phase goes with the source's data.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_towards_a_backend_removes_what_an_earlier_move_left_there_first() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake
        .write_space_file(space.id, "stale.txt", "of an earlier move");
    let earlier = openseat_store::model::Remain::new(
        space.id,
        "sales",
        Some("b"),
        openseat_store::model::RemainKind::Data,
        None,
        hub.now(),
    );
    assert!(hub.store.insert_remain(&earlier).await.unwrap());
    b.hold_prepare(true);
    let begun = b.prepares_begun();
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the target to build", || async {
        b.prepares_begun() > begun
    })
    .await;
    // A move of the space names `b`: the housekeeping leaves the row, and
    // notes its look (C131(4)).
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 0, "{report:?}");
    assert_eq!(removals(&b.fake, space.id), 0);
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!((rows.len(), rows[0].tries), (1, 1), "{rows:#?}");
    b.hold_prepare(false);
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert!(rows.is_empty(), "{rows:#?}");
    assert_eq!(removals(&b.fake, space.id), 1);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.remains, 0, "{report:?}");
    assert_eq!(removals(&b.fake, space.id), 1);
    // Only the space's own data is on `b`.
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
}

/// C131(3): while what an earlier move left on the target cannot be
/// removed, the move does not go on. Nothing of the space stopped: it is
/// still on `a`, with its data, and the row names the leftover with the
/// error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_whose_target_holds_a_leftover_that_cannot_be_removed_does_not_go_on() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake
        .write_space_file(space.id, "stale.txt", "of an earlier move");
    let earlier = openseat_store::model::Remain::new(
        space.id,
        "sales",
        Some("b"),
        openseat_store::model::RemainKind::Data,
        None,
        hub.now(),
    );
    assert!(hub.store.insert_remain(&earlier).await.unwrap());
    b.fake.set_remove_space_error(Some(Error::new(
        ErrorCode::InstanceLost,
        "the helper of `b` does not answer",
    )));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_eq!(row.phase, None);
    assert!(
        row.reason
            .as_deref()
            .is_some_and(|r| r.contains("could not be removed") && r.contains("does not go on")),
        "{row:?}"
    );
    assert!(hub.deployer.held_moves().is_empty());
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.backend.as_deref(), Some("a"));
    assert_eq!(hub.fake.space_files(space.id).unwrap()["notes.txt"], "kept");
    assert_eq!(
        b.fake.space_files(space.id).unwrap()["stale.txt"],
        "of an earlier move"
    );
    serves_on(&hub, space.id, &hub.fake).await;
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert!(rows[0].same(&earlier));
    assert!(
        rows[0]
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("does not answer")),
        "{rows:#?}"
    );
    // C160(1): the removal that the move asked for passed what the
    // backend lets a move's refusal say.
    assert_eq!(
        b.fake.move_refusals(),
        vec![("the removal of the space's data".to_owned(), space.id)]
    );
}

/// C119, with the helper's second fix round (4.3-J): a hand-over refused
/// at its last check, after its walk, leaves the tree in the neutral place
/// with its top still the space's user's. The undo goes past the refusal;
/// the source's take refuses that tree, so the source's hand-over is asked
/// first, and the second take brings the data back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_over_refused_after_its_walk_is_taken_back_by_the_undo() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.fake.cut_hand_over(space.id);
    hub.fake.refuse_hand_over_at_the_end(space.id);
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    assert_eq!(row.phase, None);
    assert!(!hub.fake.half_handed_over(space.id));
    assert_eq!(
        hand_overs(&hub.fake, space.id),
        3,
        "refused once, then finished"
    );
    assert_back(&hub, &b, space.id, &["notes.txt"]).await;
}

/// C119 (A2): a deletion changes nothing of a move until it holds the
/// space's gate. One that does not get it in time, because a step of the
/// undo is under way, leaves the move held and tried again; a later
/// deletion removes everything, on both backends and with the Hub's user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_that_waits_too_long_for_a_moves_step_leaves_the_move_as_it_was() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let failure = || Error::new(ErrorCode::InstanceLost, "the fake says no");
    hub.fake.set_move_error_of("take_space", Some(failure()));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the undo to be stuck", || async {
        phase_of(&hub, rebuild.id).await.as_deref() == Some(GIVEN_BACK)
            && !hub.deployer.held_moves().is_empty()
    })
    .await;
    let takes = || {
        hub.fake
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::TakeSpace { space: s } if *s == space.id))
            .count()
    };
    // A try of the undo is under way, and takes long.
    hub.fake.pause_move_operation("take_space", space.id, true);
    hub.until("a try to wait in `take`", || async {
        hub.clock.advance(Duration::from_secs(2));
        hub.fake.waits_in("take_space", space.id)
    })
    .await;
    let deleting = {
        let deployer = hub.deployer.clone();
        let id = space.id;
        tokio::spawn(async move { deployer.delete_space(id, Some(admin)).await })
    };
    for _ in 0..20 {
        hub.breathe().await;
    }
    hub.until("the deletion to give up", || async {
        hub.clock.advance(Duration::from_secs(61));
        deleting.is_finished()
    })
    .await;
    let refused = deleting.await.unwrap().unwrap_err();
    assert_eq!(refused.code, ErrorCode::DeployInProgress, "{refused:?}");
    // The step ends, and fails; the move is as it was: held, its phase
    // stored, and tried again.
    hub.fake.pause_move_operation("take_space", space.id, false);
    assert!(hub.store.space(space.id).await.unwrap().is_some());
    hub.until("the step to end", || async {
        !hub.fake.waits_in("take_space", space.id)
    })
    .await;
    let tried = takes();
    hub.until("another try", || async {
        hub.clock.advance(Duration::from_secs(61));
        takes() > tried
    })
    .await;
    assert_eq!(
        phase_of(&hub, rebuild.id).await.as_deref(),
        Some(GIVEN_BACK)
    );
    assert_eq!(hub.deployer.held_moves().len(), 1);
    assert!(hub.fake.handed_over(space.id));
    assert!(hub.instances(space.id, InstanceState::Ready).is_empty());

    // A later deletion removes everything, once `a` takes again (what a
    // refusing backend may still hold is said: C122).
    hub.fake.set_move_error_of("take_space", None);
    let deleted = hub
        .deployer
        .delete_space(space.id, Some(admin))
        .await
        .unwrap();
    assert_eq!(deleted.waiting, 0, "{deleted:?}");
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(!hub.fake.handed_over(space.id), "left in the neutral form");
    assert_eq!(hub.fake.space_files(space.id), None);
    assert_eq!(b.fake.space_files(space.id), None);
    assert!(hub.deployer.held_moves().is_empty());
    // Its tries end, and touch no data.
    let tried = takes() + b.fake.calls().len();
    for _ in 0..5 {
        hub.clock.advance(Duration::from_secs(61));
        hub.breathe().await;
    }
    assert_eq!(takes() + b.fake.calls().len(), tried);
}

/// C119 (A5): a run queued with the version active before a move, whose
/// record was written after the move had ended, takes the version active
/// on the target when it is picked, and does not fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_queued_with_the_old_version_after_a_move_runs_on_the_target() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.fake.share_moving_with(&b.fake);
    let admin = admin(&hub).await;
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n";
    hub.deploy(
        space.id,
        &[("openseat.toml", project), ("main.sh", "echo hello\n")],
    )
    .await;
    let old = hub.active_version(space.id).await;
    assert_eq!(old.backend.as_deref(), Some("a"));
    let first = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the first run to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.deployer
            .run(first.id)
            .await
            .unwrap()
            .state
            .is_terminal()
    })
    .await;
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["nightly"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Succeeded);
    let active = hub.active_version(space.id).await;
    assert_eq!(active.backend.as_deref(), Some("b"));
    b.fake
        .set_run_behaviour(openseat_exec::fake::RunBehaviour::succeeds(&[(
            "index.html",
            "<p>fake</p>",
        )]));

    // As a request that read the active version before the move and
    // stored its run after the move's end.
    let mut late = hub.store.run(first.id).await.unwrap().unwrap();
    late.id = openseat_types::id::RunId::new();
    late.created_at = hub.now();
    late.updated_at = hub.now();
    late.revision = 1;
    late.version_id = old.id;
    late.version_number = old.number;
    late.state = RunState::Queued;
    late.exit_code = None;
    late.reason = None;
    late.message = None;
    late.started_at = None;
    late.finished_at = None;
    late.instance_id = None;
    late.time_limit = None;
    late.scheduled_for = None;
    hub.store.insert_run(&late).await.unwrap();
    hub.until("the late run to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.deployer.run(late.id).await.unwrap().state.is_terminal()
    })
    .await;
    let ran = hub.deployer.run(late.id).await.unwrap();
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.version_id, active.id);
    assert_eq!(ran.version_number, active.number);
}

/// C119 (A6): a deployer with no check of unprotected backends refuses
/// every move, as it refuses every `public`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployer_without_a_check_of_unprotected_backends_refuses_a_move() {
    let (hub, _b) = Hub::with_backends_a_and_b_unchecked().await;
    let space = hub.space("sales").await;
    hub.deploy(space.id, &fastapi_files(&project("sales", ""), MAIN_PY))
        .await;
    let space = hub.reload(space.id).await;
    let refused = hub
        .deployer
        .move_refusal(&space, "b", true, Some(hub.user))
        .await
        .unwrap()
        .expect("refused");
    assert_eq!(refused.code, ErrorCode::SafeguardsBackendUnprotected);
}

/// C119 (A8): a move whose activation was stored, though its answer was an
/// error, finishes, and its deployment is not recorded as failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_move_never_leaves_its_deployment_failed() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    // The step after the activation's write fails: the environment's use
    // is refused once the space is recorded on the target.
    hub.refuse_writes(
        ("refuse_touch", "the test refuses it"),
        "UPDATE OF last_used_at",
        "environments",
        Some("EXISTS (SELECT 1 FROM spaces WHERE backend = 'b')"),
        Some("EXISTS (SELECT 1 FROM spaces WHERE backend = 'b')"),
    )
    .await;
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    hub.allow_writes("refuse_touch", "environments").await;
    let row = &done.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
    let deployment = hub.deployment(row.deployment_id.unwrap()).await;
    assert_eq!(
        deployment.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&deployment)
    );
    assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
}

// ----- A Hub stopped during a move -----

/// Where a Hub is stopped: the operation it waits in, and the phase
/// stored then.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// After `stopping` was stored (written back from `draining`).
    Stopping,
    /// After `draining`, before emptiness is asked.
    Draining,
    /// After `handed_over`, before the source hands over.
    HandedOver,
    /// After the hand-over and `taken`, before the target takes.
    Taken,
    /// After the take and `deploying`, while the new instance starts.
    Deploying,
    /// After the activation of the move was stored, before its end.
    Activated,
    /// As `Activated`, with no version left on the source: every version
    /// of the space is recorded on the target.
    ActivatedNoOlder,
    /// An empty source: after the target made its empty directory, before
    /// `deploying` was stored.
    PreparedEmpty,
    /// The new version failed to start, and the undo had the source take
    /// the data back; before the undo's end was stored.
    UndoTookBack,
    /// The source's hand-over was cut off part-way: the tree is in the
    /// neutral place, its top not given yet (C119).
    HandOverCut,
    /// The Hub may not work from a moment during the hand-over (C58(2)):
    /// the hand-over, handed to the backend already, ends, and no step
    /// begins after it; then the Hub stops.
    MayNotWorkInHandOver,
}

/// What the next Hub finds at its start (C119).
#[derive(Clone, Copy, Debug)]
enum Restart {
    /// Nothing more.
    Plain,
    /// The source's helper does not answer the first repeat of its
    /// hand-over; it answers again later.
    HelperDownOnce,
    /// The store cannot read versions while the move is first settled.
    StoreUnreadable,
    /// The source's repeated hand-over waits until let go.
    OperationWaits,
    /// A newer node gave the space an owner this release cannot read.
    GivenAway,
}

/// Waits until the rebuild is over and its spaces have their end, with
/// time passing for the task that tries a move again.
async fn ended_in_time(hub: &Hub, id: RebuildId) -> Rebuild {
    for _ in 0..400 {
        let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
        if rebuild.state != RebuildState::Running
            && rebuild.spaces.iter().all(|s| {
                !matches!(
                    s.state,
                    RebuildSpaceState::Waiting | RebuildSpaceState::Deploying
                )
            })
        {
            return rebuild;
        }
        hub.clock.advance(Duration::from_secs(2));
        for _ in 0..5 {
            hub.breathe().await;
        }
    }
    panic!(
        "the rebuild did not end: {:?}",
        hub.deployer.rebuild(id).await.unwrap()
    );
}

/// The operations on a space's data that a fake was asked for, in order.
fn data_calls(fake: &FakeBackend, space: SpaceId) -> Vec<&'static str> {
    fake.calls()
        .iter()
        .filter_map(|c| match c {
            Call::SpaceDataEmpty { space: s } if *s == space => Some("empty"),
            Call::HandOverSpace { space: s } if *s == space => Some("hand_over"),
            Call::TakeSpace { space: s } if *s == space => Some("take"),
            _ => None,
        })
        .collect()
}

fn hand_overs(fake: &FakeBackend, space: SpaceId) -> usize {
    fake.calls()
        .iter()
        .filter(|c| matches!(c, Call::HandOverSpace { space: s } if *s == space))
        .count()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Runs a move until `stop`, stops that Hub, starts the next on the same
/// host as a Hub's start does, and returns what it shows once the move
/// has ended: whether the space ended on `b`.
fn stopped_at(stop: Stop) -> bool {
    stopped_at_with(stop, Restart::Plain)
}

/// [`stopped_at`], with what the next Hub finds at its start.
fn stopped_at_with(stop: Stop, restart: Restart) -> bool {
    let first = runtime();
    let (host, b, space, rebuild) = first.block_on(async {
        let Moving {
            hub,
            b,
            admin,
            space,
        } = moving().await;
        if !matches!(stop, Stop::PreparedEmpty) {
            hub.fake.write_space_file(space.id, "notes.txt", "kept");
        }
        // Where the Hub stops: the operation a fake waits in, and the phase
        // stored then, when the test knows it.
        let (fake, op, phase) = match stop {
            Stop::Stopping | Stop::Draining => {
                (hub.fake.clone(), "space_data_empty", Some(DRAINING))
            }
            Stop::HandedOver | Stop::MayNotWorkInHandOver => {
                (hub.fake.clone(), "hand_over_space", Some(HANDED_OVER))
            }
            Stop::HandOverCut => {
                hub.fake.cut_hand_over(space.id);
                (hub.fake.clone(), "hand_over_space_cut", Some(HANDED_OVER))
            }
            Stop::Taken => (b.fake.clone(), "take_space", Some(TAKEN)),
            Stop::Deploying | Stop::Activated | Stop::ActivatedNoOlder => {
                (b.fake.clone(), "", Some(DEPLOYING))
            }
            Stop::PreparedEmpty => (b.fake.clone(), "prepare_space_done", Some(DRAINING)),
            Stop::UndoTookBack => (hub.fake.clone(), "take_space_done", None),
        };
        if op.is_empty() {
            b.fake.push_behaviour(Behaviour::NeverReady);
        } else {
            fake.pause_move_operation(op, space.id, true);
        }
        if matches!(stop, Stop::UndoTookBack) {
            b.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
        }
        // What the Hub asks before work and before each step on a backend
        // (C57(3), C58(2)): its lease renewed in time.
        let may_work = Arc::new(std::sync::atomic::AtomicBool::new(true));
        if matches!(stop, Stop::MayNotWorkInHandOver) {
            let gate = Arc::clone(&may_work);
            hub.deployer.gate_starts(Arc::new(move || {
                gate.load(std::sync::atomic::Ordering::SeqCst)
            }));
        }
        let rebuild = hub
            .deployer
            .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
            .await
            .unwrap();
        hub.until("the move to reach its phase", || async {
            (phase.is_none() || phase_of(&hub, rebuild.id).await.as_deref() == phase)
                && (op.is_empty() && starts(&b.fake) > 0
                    || !op.is_empty() && fake.waits_in(op, space.id))
        })
        .await;
        match stop {
            Stop::MayNotWorkInHandOver => {
                // The lease is not renewed from now on, while the source
                // hands the space's data over.
                may_work.store(false, std::sync::atomic::Ordering::SeqCst);
                hub.fake
                    .pause_move_operation("hand_over_space", space.id, false);
                hub.until("the hand-over under way to end", || async {
                    hub.fake.handed_over(space.id)
                })
                .await;
                for _ in 0..200 {
                    hub.breathe().await;
                }
                hub.clock.advance(Duration::from_secs(60));
                for _ in 0..200 {
                    hub.breathe().await;
                }
                // No step after it: neither the target's take nor any
                // step of an undo on the source.
                assert_eq!(
                    data_calls(&hub.fake, space.id),
                    ["empty", "hand_over"],
                    "a step began on the source while the Hub could not work"
                );
                assert!(
                    data_calls(&b.fake, space.id).is_empty(),
                    "a step began on the target while the Hub could not work"
                );
                assert!(hub.fake.handed_over(space.id));
            }
            Stop::Stopping => {
                hub.on_the_database(&format!(
                    "UPDATE rebuild_spaces SET phase = '{STOPPING}' WHERE rebuild_id = '{}'",
                    rebuild.id
                ))
                .await;
            }
            Stop::Activated | Stop::ActivatedNoOlder => {
                // As the activation does: the version stored, active, and
                // the space on `b`, in one step.
                let space_row = hub.reload(space.id).await;
                let mut version = hub.active_version(space.id).await;
                version.id = openseat_types::id::VersionId::new();
                version.number += 1;
                version.backend = Some("b".into());
                hub.store.insert_version(&version).await.unwrap();
                let mut moved = space_row.clone();
                moved.active_version_id = Some(version.id);
                moved.backend = Some("b".into());
                hub.store
                    .update_space_moved(&moved, "a", "b")
                    .await
                    .unwrap();
                if matches!(stop, Stop::ActivatedNoOlder) {
                    hub.on_the_database(&format!(
                        "UPDATE versions SET backend = 'b' WHERE space_id = '{}'",
                        space.id
                    ))
                    .await;
                }
            }
            _ => {}
        }
        // The operation is let go only in this Hub's runtime, which ends
        // now: nothing of it goes on.
        (hub.host.clone(), b, space.id, rebuild.id)
    });
    first.shutdown_background();

    let next = runtime();
    let moved = next.block_on(async {
        // The stopped Hub's store is let go before the next opens it.
        let Host {
            dir,
            layout,
            store,
            at,
            fake,
            backend,
            clock,
            keys,
            user,
            registry,
            dispatch,
            allow_public,
            visibility_check,
            deploy_check,
        } = host;
        drop(store);
        let mut opened = None;
        for _ in 0..500 {
            match at.open(clock.wall_ms()).await {
                Ok(store) => {
                    opened = Some(store);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        let host = Host {
            dir,
            layout,
            store: Arc::new(openseat_store::testing_faults::Faulty::new(
                opened.expect("the stopped Hub lets go of its database"),
            )),
            at,
            fake,
            backend,
            clock,
            keys,
            user,
            registry,
            dispatch,
            allow_public,
            visibility_check,
            deploy_check,
        };
        // What waited is let go: the next Hub's calls go through.
        for op in [
            "space_data_empty",
            "hand_over_space",
            "hand_over_space_cut",
            "take_space",
            "take_space_done",
            "prepare_space_done",
        ] {
            host.fake.pause_move_operation(op, space, false);
            b.fake.pause_move_operation(op, space, false);
        }
        b.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
        let before = hand_overs(&host.fake, space);
        match restart {
            Restart::HelperDownOnce => host.fake.set_move_error_of(
                "hand_over_space",
                Some(Error::new(
                    ErrorCode::IsolationProtectionMissing,
                    "openseat-helper cannot be reached",
                )),
            ),
            Restart::OperationWaits => {
                host.fake
                    .pause_move_operation("hand_over_space", space, true);
                // The next Hub starts an hour later: the space is held
                // since the time stored with the move (C126(10)).
                host.clock.advance(Duration::from_secs(3600));
            }
            Restart::Plain | Restart::StoreUnreadable | Restart::GivenAway => {}
        }
        let hub = Hub::on_a_and_b(host, config(), &b);
        hub.deployer.recover().await.unwrap();
        if matches!(restart, Restart::GivenAway) {
            hub.give_to_an_unknown_owner(space).await;
            let rows = async || hub.store.rebuild(rebuild).await.unwrap().unwrap().1;
            let (row, calls) = (rows().await, data_calls(&hub.fake, space));
            hub.deployer.resume_rebuild().await.unwrap();
            for _ in 0..40 {
                hub.clock.advance(Duration::from_secs(1));
                hub.breathe().await;
            }
            assert_eq!(rows().await, row, "the row of the move");
            assert_eq!(data_calls(&hub.fake, space), calls, "its data");
            assert!(hub.deployer.held_moves().is_empty());
            hub.give_back(space).await;
        }
        let specs = hub.deployer.wanted_specs().await.unwrap();
        assert_eq!(specs.moving, [space], "{stop:?}");
        hub.dispatcher.adopt(specs.wanted).await.unwrap();
        if matches!(restart, Restart::StoreUnreadable) {
            hub.on_the_database("ALTER TABLE versions RENAME TO versions_away")
                .await;
        }
        // The start waits for no operation of the move (C119).
        tokio::time::timeout(Duration::from_secs(20), hub.deployer.resume_rebuild())
            .await
            .unwrap_or_else(|_| panic!("{stop:?}, {restart:?}: the start waits for the move"))
            .unwrap();
        match restart {
            Restart::Plain | Restart::GivenAway => {}
            Restart::HelperDownOnce => {
                hub.until("the repeated hand-over to fail", || async {
                    hand_overs(&hub.fake, space) > before
                })
                .await;
                for _ in 0..20 {
                    hub.breathe().await;
                }
                // Not given up: the data is still with the Hub's user, and
                // the hand-over is asked again (C119).
                assert!(hub.fake.handed_over(space), "{stop:?}");
                assert_eq!(
                    phase_of(&hub, rebuild).await.as_deref(),
                    Some(HANDED_OVER),
                    "{stop:?}"
                );
                hub.fake.set_move_error_of("hand_over_space", None);
            }
            Restart::StoreUnreadable => {
                hub.until("the first try to fail", || async {
                    !hub.deployer.held_moves().is_empty()
                })
                .await;
                // Held, not open: a deployment of the space waits.
                let held = hub.deployer.held_moves();
                assert!(held[0].contains("`sales`"), "{held:?}");
                assert!(hub.instances(space, InstanceState::Ready).is_empty());
                // C122 (E5): an owner's deployment reaches the space's gate
                // and waits there: it does not start the space while the
                // move is not ended.
                let waiting = hub
                    .begin(space, &fastapi_files(&project("sales", ""), MAIN_PY))
                    .await;
                hub.until_state(waiting.id, DeploymentState::Starting).await;
                for _ in 0..100 {
                    hub.breathe().await;
                }
                let still = hub.deployment(waiting.id).await;
                assert_eq!(still.state, DeploymentState::Starting, "{still:?}");
                assert!(hub.instances(space, InstanceState::Ready).is_empty());
                hub.deployer.cancel_deployment(waiting.id).await.unwrap();
                hub.on_the_database("ALTER TABLE versions_away RENAME TO versions")
                    .await;
            }
            Restart::OperationWaits => {
                hub.until("the repeated hand-over to wait", || async {
                    hub.fake.waits_in("hand_over_space", space)
                })
                .await;
                // C122(4): named from the moment it is held, before any try
                // failed.
                let held = hub.deployer.held_moves();
                assert_eq!(held.len(), 1, "{held:?}");
                let (_, rows) = hub.store.rebuild(rebuild).await.unwrap().unwrap();
                let stored = rows[0].held_since.unwrap();
                assert!(stored < hub.now() - 3_000_000, "{stored}");
                let since = openseat_types::api::Timestamp::from_millis(stored);
                assert!(
                    held[0].contains("`sales`")
                        && held[0].contains(&format!("stopped since {since}"))
                        && held[0].contains("its step is under way"),
                    "{held:?}"
                );
                hub.fake
                    .pause_move_operation("hand_over_space", space, false);
            }
        }
        let done = ended_in_time(&hub, rebuild).await;
        let row = &done.spaces[0];
        assert_eq!(row.phase, None, "{stop:?}");
        let moved = row.state == RebuildSpaceState::Succeeded;
        let files: &[&str] = if matches!(stop, Stop::PreparedEmpty) {
            &[]
        } else {
            &["notes.txt"]
        };
        if moved {
            assert_moved(&hub, &b, space, Some(files)).await;
        } else {
            assert_eq!(row.state, RebuildSpaceState::Failed, "{stop:?}: {row:?}");
            assert_back(&hub, &b, space, files).await;
        }
        moved
    });
    next.shutdown_background();
    moved
}

/// [4.1-E] A Hub stopped after each phase in turn: at its start the move
/// either finishes or the space serves on its source with its data back;
/// never neither, never both.
#[test]
fn a_hub_stopped_after_each_phase_finishes_or_undoes_the_move() {
    for (stop, finishes) in [
        (Stop::Stopping, false),
        (Stop::Draining, false),
        (Stop::HandedOver, false),
        (Stop::Taken, false),
        (Stop::Deploying, false),
        (Stop::Activated, true),
    ] {
        assert_eq!(stopped_at(stop), finishes, "{stop:?}");
    }
}

/// C114(1): a Hub stopped after the undo had the source take the data
/// back, before the undo's end was stored. At its next start the undo is
/// repeated from where it was: only the source's take, which confirms.
#[test]
fn a_hub_stopped_after_the_undo_took_the_data_back_ends_the_undo() {
    assert!(!stopped_at(Stop::UndoTookBack));
}

/// C119 (A1): a hand-over cut off part-way, the Hub stopped, and at the
/// next start the source's helper does not answer the first repeat. The
/// hand-over is asked again until it is finished, and then the move is
/// undone: the data is whole, on the source only.
#[test]
fn a_hand_over_cut_off_part_way_is_finished_before_the_undo_after_a_restart() {
    assert!(!stopped_at_with(Stop::HandOverCut, Restart::HelperDownOnce));
}

/// C119 (A3): a store that cannot be read when a stopped Hub's move is
/// first settled leaves the space held, and the move is tried again.
#[test]
fn a_start_that_cannot_read_a_move_leaves_the_space_held() {
    assert!(!stopped_at_with(Stop::HandedOver, Restart::StoreUnreadable));
}

/// C119 (A4): at a start, the operations of a move a stopped Hub left are
/// not waited for: the start ends while the repeated hand-over waits.
#[test]
fn a_start_does_not_wait_for_the_operations_of_a_move() {
    assert!(!stopped_at_with(Stop::HandedOver, Restart::OperationWaits));
}

/// C58(2): a Hub that may not work from a moment during a move's
/// hand-over lets the hand-over end and begins no step after it; the next
/// Hub's start finds the move where it stopped and undoes it: the data is
/// whole, on the source only.
#[test]
fn a_move_begins_no_step_while_the_hub_may_not_work_and_the_next_start_recovers_it() {
    assert!(!stopped_at(Stop::MayNotWorkInHandOver));
}

/// C114(4): a Hub stopped after an empty source's move made its directory
/// on the target. The undo leaves no directory there.
#[test]
fn a_hub_stopped_after_the_target_made_an_empty_directory_leaves_none_there() {
    assert!(!stopped_at(Stop::PreparedEmpty));
}

/// C114(8): a Hub stopped after the activation, with no version left on
/// the source. The move finishes, and the target's directory, which holds
/// the space's data now, is not taken for the source's and removed.
#[test]
fn a_hub_stopped_after_the_activation_never_takes_the_target_for_the_source() {
    assert!(stopped_at(Stop::ActivatedNoOlder));
}

/// The owner's token is refused until the owner approves the new backend
/// (C56): the approval differs in its backend after a move.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_move_the_owners_approval_differs_in_its_backend() {
    let Moving {
        hub,
        b: _b,
        admin,
        space,
    } = moving().await;
    let everything = approval::everything(&space, hub.user, 1);
    hub.store
        .set_approved(space.id, &everything, 1)
        .await
        .unwrap();
    let approved = hub.store.space_hub(space.id).await.unwrap().approved;
    assert!(approval::differing(&approved, &space).is_empty());
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    ended(&hub, rebuild.id).await;
    let moved = hub.reload(space.id).await;
    let parts = approval::differing(&approved, &moved);
    assert!(parts.contains(&Part::Backend), "{parts:?}");
    assert!(!approval::is_approved(
        &approved,
        &moved,
        moved.active_version_id
    ));
}

/// C131(2), D2: an undo before the hand-over finds on the target a
/// directory with something in it, which is not the space's data. It is
/// not removed with the undo; the row written with the move's first phase
/// names it, with why, and the row for the source ends with the undo. The
/// space is back on its source with its data.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_before_the_hand_over_names_a_directory_on_the_target_that_is_not_empty() {
    let Moving {
        hub,
        b,
        admin,
        space,
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    b.fake.write_space_file(space.id, "stale.txt", "old");
    hub.fake.set_move_error_of(
        "space_data_empty",
        Some(openseat_exec::error::refused(
            "the step",
            "the fake says no",
        )),
    );
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let done = ended(&hub, rebuild.id).await;
    assert_eq!(done.spaces[0].state, RebuildSpaceState::Failed, "{done:?}");
    hub.fake.set_move_error_of("space_data_empty", None);
    assert_eq!(hub.reload(space.id).await.backend.as_deref(), Some("a"));
    assert_eq!(hub.fake.space_files(space.id).unwrap()["notes.txt"], "kept");
    assert_eq!(b.fake.space_files(space.id).unwrap()["stale.txt"], "old");
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].backend.as_deref(), Some("b"));
    assert!(
        rows[0]
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("not empty")),
        "{rows:#?}"
    );
}

/// C131(2), D4, D11: the move's stored row names its source, and rows
/// name both places from the first phase on. A move whose end cannot be
/// stored (here: the store refuses to delete a row of remains, or to
/// write one) is not let go: it stays held, and the Hub tries again; once
/// the store answers, it finishes, and no row is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_whose_end_cannot_be_stored_stays_held_and_finishes_later() {
    for refused in ["DELETE", "INSERT"] {
        let Moving {
            hub,
            b,
            admin,
            space,
        } = moving().await;
        hub.fake.write_space_file(space.id, "notes.txt", "kept");
        b.fake.pause_move_operation("take_space", space.id, true);
        let rebuild = hub
            .deployer
            .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
            .await
            .unwrap();
        hub.until("the move to wait in `take`", || async {
            b.fake.waits_in("take_space", space.id)
        })
        .await;
        let (_, stored) = hub.store.rebuild(rebuild.id).await.unwrap().unwrap();
        assert_eq!(stored[0].from_backend.as_deref(), Some("a"));
        let mut on: Vec<_> = hub
            .store
            .remains_of(space.id)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.backend.unwrap())
            .collect();
        on.sort();
        assert_eq!(on, ["a", "b"]);

        hub.refuse_writes(
            ("refused", "the store refuses"),
            refused,
            "remains",
            None,
            None,
        )
        .await;
        b.fake.pause_move_operation("take_space", space.id, false);
        for _ in 0..200 {
            hub.clock.advance(Duration::from_secs(1));
            hub.breathe().await;
        }
        assert_eq!(hub.deployer.held_moves().len(), 1, "{refused}");
        assert!(hub.events.last("space.moved").is_none(), "{refused}");

        hub.allow_writes("refused", "remains").await;
        hub.until("the move to finish", || async {
            hub.clock.advance(Duration::from_secs(5));
            hub.events.last("space.moved").is_some()
        })
        .await;
        let done = ended(&hub, rebuild.id).await;
        assert_eq!(
            done.spaces[0].state,
            RebuildSpaceState::Succeeded,
            "{done:?}"
        );
        assert_moved(&hub, &b, space.id, Some(&["notes.txt"])).await;
        assert!(hub.deployer.held_moves().is_empty());
        assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    }
}

/// DL-4: a move skips a space of an unknown owner, also one given away
/// after the request, and moves the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_skips_a_space_of_an_unknown_owner() {
    let m = moving().await;
    let mut others = Vec::new();
    for name in ["ingest", "board"] {
        let space = m.hub.space(name).await;
        m.hub
            .deploy(space.id, &fastapi_files(&project(name, ""), MAIN_PY))
            .await;
        others.push(space.id);
    }
    m.hub.give_to_an_unknown_owner(others[0]).await;
    let (stops, starts) = (m.hub.stops().len(), m.b.fake.instance_count());
    // `board` is given away while `sales` is moved.
    m.b.hold_prepare(true);
    let started = m
        .hub
        .deployer
        .start_rebuild(
            m.admin,
            to_b(&["ingest", "sales", "board"]),
            &|_| true,
            &|_| true,
            &|_| true,
        )
        .await
        .unwrap();
    m.hub
        .until("the build on `b`", || async { m.b.prepares_begun() == 1 })
        .await;
    m.hub.give_to_an_unknown_owner(others[1]).await;
    m.b.hold_prepare(false);
    let rebuild = ended(&m.hub, started.id).await;
    for row in &rebuild.spaces {
        if row.space.as_str() == "sales" {
            assert_eq!(row.state, RebuildSpaceState::Succeeded, "{row:?}");
        } else {
            assert_eq!(row.state, RebuildSpaceState::Skipped, "{row:?}");
            assert_eq!(
                row.reason.as_deref(),
                Some(openseat_deploy::rebuild::OWNER_NOT_KNOWN)
            );
        }
    }
    assert_eq!(
        m.hub.stops().len(),
        stops + 1,
        "only `sales` stopped on `a`"
    );
    assert_eq!(m.b.fake.instance_count(), starts + 1, "and runs on `b`");
    for id in others {
        assert_eq!(m.hub.reload(id).await.backend.as_deref(), Some("a"));
    }
}

/// DL-4: the move a stopped Hub left of a space whose owner is unknown now is left as
/// it is, row and data. Once an account owns the space again, the next
/// start ends the move.
#[test]
fn a_start_leaves_the_move_of_a_space_of_an_unknown_owner_as_it_is() {
    assert!(!stopped_at_with(Stop::HandedOver, Restart::GivenAway));
}

/// DL-4: what a move left of a space of an unknown owner on a backend nothing here
/// names stays: a newer node may know what names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_move_left_of_a_space_of_an_unknown_owner_is_not_removed() {
    let Moving {
        hub, admin, space, ..
    } = moving().await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    let old = hub.active_version(space.id).await;
    hub.fake.set_remove_space_error(Some(Error::new(
        ErrorCode::InstanceLost,
        "the helper of `a` does not answer",
    )));
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    ended(&hub, rebuild.id).await;
    hub.fake.set_remove_space_error(None);
    hub.store.delete_version(old.id, hub.now()).await.unwrap();
    hub.give_to_an_unknown_owner(space.id).await;
    let before = removals(&hub.fake, space.id);
    let pass = hub.deployer.remains_pass().await.unwrap();
    assert_eq!((pass.removed, pass.waiting.len()), (0, 1), "{pass:?}");
    assert_eq!(removals(&hub.fake, space.id), before);
    assert_eq!(hub.store.remains_of(space.id).await.unwrap().len(), 1);
    hub.give_back(space.id).await;
    let pass = hub.deployer.remains_pass().await.unwrap();
    assert_eq!(pass.removed, 1, "{pass:?}");
}

/// DL-4: a space given away while its move is built is not stopped where
/// it is: what stops it and moves its data is the newer node's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_stops_nothing_of_a_space_given_away_during_its_build() {
    let m = moving().await;
    m.b.hold_prepare(true);
    let started = m
        .hub
        .deployer
        .start_rebuild(m.admin, to_b(&["sales"]), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    m.hub
        .until("the build on `b`", || async { m.b.prepares_begun() == 1 })
        .await;
    m.hub.give_to_an_unknown_owner(m.space.id).await;
    m.b.hold_prepare(false);
    let rebuild = ended(&m.hub, started.id).await;
    let row = &rebuild.spaces[0];
    assert_eq!(row.state, RebuildSpaceState::Failed, "{row:?}");
    let deployment = m.hub.deployment(row.deployment_id.unwrap()).await;
    assert_eq!(deployment.error_code, Some(ErrorCode::NodeSpaceElsewhere));
    assert!(m.hub.stops().is_empty(), "stopped on `a`");
    assert!(!m.hub.fake.handed_over(m.space.id), "its data was moved");
    assert_eq!(m.hub.reload(m.space.id).await.backend.as_deref(), Some("a"));
}
