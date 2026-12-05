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
use openseat_exec::{Capabilities, Established, Protection};
use openseat_store::model::{DeploymentState, Space, SpaceMail, User};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, IntegrationRepo, MailRepo, RebuildRepo, RunRepo, SpaceRepo,
    UserRepo,
};
use openseat_store::sqlite::SqliteStore;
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
        .start_rebuild(admin, to_b(&["sales"]))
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
        .activate_version(space.id, hub.user, 1, false)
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
        .start_rebuild(admin, to_b(&["sales"]))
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
        .start_rebuild(admin, to_b(&["sales"]))
        .await
        .unwrap();
    hub.until("the move to wait in `take`", || async {
        b.fake.waits_in("take_space", space.id)
    })
    .await;
    assert_eq!(phase_of(&hub, rebuild.id).await.as_deref(), Some(TAKEN));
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
/// one side with its data, never on both, never on neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_that_fails_at_each_step_leaves_the_space_on_one_side_with_its_data() {
    let failure = || Error::new(ErrorCode::InstanceLost, "the fake says no");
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
            .start_rebuild(admin, to_b(&["sales"]))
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
        .start_rebuild(admin, to_b(&["sales"]))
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

    hub.fake.set_move_error_of("take_space", None);
    // The task that drives rebuilds tries again after its pauses.
    for _ in 0..200 {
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
        .start_rebuild(admin, to_b(&["sales"]))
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
        .start_rebuild(admin, to_b(&["sales"]))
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
        .start_rebuild(admin, to_b(&["sales"]))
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
        .start_rebuild(admin, to_b(&["sales", "zeta"]))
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
    for _ in 0..12 {
        hub.clock.advance(Duration::from_secs(61));
        for _ in 0..5 {
            hub.breathe().await;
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
    hub.on_the_database(
        "CREATE TRIGGER refuse_moves BEFORE UPDATE OF backend ON spaces \
         WHEN NEW.backend IS NOT OLD.backend \
         BEGIN SELECT RAISE(ABORT, 'the test refuses it'); END",
    )
    .await;
    let rebuild = hub
        .deployer
        .start_rebuild(admin, to_b(&["nightly"]))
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

    hub.on_the_database("DROP TRIGGER refuse_moves").await;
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
        .start_rebuild(admin, to_b(&["sales"]))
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
        .start_rebuild(admin, to_b(&["sales"]))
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

/// C114(8): deleting a space whose move holds it, its data with the Hub's
/// user, ends the hold and removes that data.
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
        .start_rebuild(admin, to_b(&["sales"]))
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
    tokio::time::timeout(
        Duration::from_secs(10),
        hub.deployer.delete_space(space.id, Some(admin)),
    )
    .await
    .expect("the deletion does not wait for the move")
    .unwrap();
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(!hub.fake.handed_over(space.id), "left in the neutral form");
    assert_eq!(hub.fake.space_files(space.id), None);
    assert_eq!(b.fake.space_files(space.id), None);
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
        .start_rebuild(admin, to_b(&["sales"]))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendWeaker, "{refused:?}");
    assert_eq!(
        refused.detail.unwrap()["lost"],
        serde_json::json!(["peer_isolation"])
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
        async move { deployer.start_rebuild(admin, request).await.unwrap_err() }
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
        .start_rebuild(admin, to_b(&["sales"]))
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
        .start_rebuild(admin, to_b(&["nightly"]))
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
            Stop::HandedOver => (hub.fake.clone(), "hand_over_space", Some(HANDED_OVER)),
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
        let rebuild = hub
            .deployer
            .start_rebuild(admin, to_b(&["sales"]))
            .await
            .unwrap();
        hub.until("the move to reach its phase", || async {
            (phase.is_none() || phase_of(&hub, rebuild.id).await.as_deref() == phase)
                && (op.is_empty() && starts(&b.fake) > 0
                    || !op.is_empty() && fake.waits_in(op, space.id))
        })
        .await;
        match stop {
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
            fake,
            backend,
            clock,
            keys,
            user,
            registry,
            dispatch,
            allow_public,
        } = host;
        drop(store);
        let mut opened = None;
        for _ in 0..500 {
            match SqliteStore::open(&layout.database(), clock.wall_ms()).await {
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
            store: Arc::new(opened.expect("the stopped Hub lets go of its database")),
            fake,
            backend,
            clock,
            keys,
            user,
            registry,
            dispatch,
            allow_public,
        };
        // What waited is let go: the next Hub's calls go through.
        for op in [
            "space_data_empty",
            "hand_over_space",
            "take_space",
            "take_space_done",
            "prepare_space_done",
        ] {
            host.fake.pause_move_operation(op, space, false);
            b.fake.pause_move_operation(op, space, false);
        }
        b.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
        let hub = Hub::on_a_and_b(host, config(), &b);
        hub.deployer.recover().await.unwrap();
        let specs = hub.deployer.wanted_specs().await.unwrap();
        assert_eq!(specs.moving, [space], "{stop:?}");
        hub.dispatcher.adopt(specs.wanted).await.unwrap();
        hub.deployer.resume_rebuild().await.unwrap();
        let done = ended(&hub, rebuild).await;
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
        .start_rebuild(admin, to_b(&["sales"]))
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
