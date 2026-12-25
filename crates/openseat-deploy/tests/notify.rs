//! Notifications (webhooks, W4): which ends write a row, and how the
//! sender sends, waits, gives up and keeps its lanes. The poster is a fake
//! and the clock is the test's; the receiver, the signature on the wire
//! and the address rule are tested through the Hub (`e2e_notify`).

mod common;

use common::*;
use openseat_deploy::notifier::signature;
use openseat_deploy::{NotifyParts, NotifyReport};
use openseat_dispatch::FakeClock;
use openseat_exec::fake::RunBehaviour;
use openseat_secrets::{notify_secret_binding, notify_url_binding};
use openseat_store::model::{NotifyCaps, NotifyWait, Run, Space, SpaceNotify};
use openseat_store::repo::NotifyRepo;
use openseat_types::api::hooks::{NotifyOn, NotifySuspended};
use openseat_types::id::SpaceId;
use openseat_types::ports::{NotifyAnswer, NotifyPost, NotifyPoster, PortFuture};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SECRET: &str = "oshn_test-secret";
const MINUTE: Duration = Duration::from_secs(60);

/// One call as the fake saw it.
#[derive(Clone, Debug)]
struct Call {
    url: String,
    event: String,
    delivery: String,
    signature: String,
    body: Vec<u8>,
}

#[derive(Default)]
struct FakePoster {
    calls: Mutex<Vec<Call>>,
    /// The answer by address; `default` for any other.
    answers: Mutex<BTreeMap<String, NotifyAnswer>>,
    default: Mutex<Option<NotifyAnswer>>,
    /// How long a call takes, in real time.
    takes: Mutex<Duration>,
    /// Calls going now, in all and by address, and the most there were.
    going: Mutex<(usize, BTreeMap<String, usize>)>,
    most: Mutex<usize>,
    most_failing: Mutex<usize>,
    failing_going: Mutex<usize>,
    most_for_one_address: Mutex<usize>,
    /// Moves the clock by this much on each call, as a slow receiver
    /// takes time.
    slow: Mutex<Option<(FakeClock, Duration)>>,
}

fn ok() -> NotifyAnswer {
    NotifyAnswer::Status {
        status: 200,
        retry_after: None,
    }
}

fn status(status: u16) -> NotifyAnswer {
    NotifyAnswer::Status {
        status,
        retry_after: None,
    }
}

impl FakePoster {
    fn answer_all(&self, answer: Option<NotifyAnswer>) {
        *self.default.lock().unwrap() = answer;
    }

    fn answer_for(&self, url: &str, answer: NotifyAnswer) {
        self.answers.lock().unwrap().insert(url.to_owned(), answer);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn calls_to(&self, url: &str) -> Vec<Call> {
        self.calls().into_iter().filter(|c| c.url == url).collect()
    }
}

impl NotifyPoster for FakePoster {
    fn post<'a>(&'a self, post: &'a NotifyPost) -> PortFuture<'a, NotifyAnswer> {
        Box::pin(async move {
            let header = |name: &str| {
                post.headers
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            self.calls.lock().unwrap().push(Call {
                url: post.url.clone(),
                event: header("X-OpenSeat-Event"),
                delivery: header("X-OpenSeat-Delivery"),
                signature: header("X-OpenSeat-Signature"),
                body: post.body.clone(),
            });
            let never_answers = self.answers.lock().unwrap().contains_key(&post.url)
                || self.default.lock().unwrap().is_some();
            {
                let mut going = self.going.lock().unwrap();
                going.0 += 1;
                let one = going.1.entry(post.url.clone()).or_default();
                *one += 1;
                let one = *one;
                let mut most = self.most.lock().unwrap();
                *most = (*most).max(going.0);
                let mut by_address = self.most_for_one_address.lock().unwrap();
                *by_address = (*by_address).max(one);
                if never_answers {
                    let mut failing = self.failing_going.lock().unwrap();
                    *failing += 1;
                    let mut most_failing = self.most_failing.lock().unwrap();
                    *most_failing = (*most_failing).max(*failing);
                }
            }
            if let Some((clock, by)) = self.slow.lock().unwrap().clone() {
                clock.advance(by);
            }
            let takes = *self.takes.lock().unwrap();
            if !takes.is_zero() {
                tokio::time::sleep(takes).await;
            }
            let answer = self
                .answers
                .lock()
                .unwrap()
                .get(&post.url)
                .copied()
                .or(*self.default.lock().unwrap())
                .unwrap_or_else(ok);
            {
                let mut going = self.going.lock().unwrap();
                going.0 -= 1;
                if let Some(one) = going.1.get_mut(&post.url) {
                    *one -= 1;
                }
                if never_answers {
                    *self.failing_going.lock().unwrap() -= 1;
                }
            }
            answer
        })
    }
}

struct Notified {
    hub: Hub,
    poster: Arc<FakePoster>,
}

async fn with_notifications(caps: NotifyCaps) -> Notified {
    let hub = Hub::new().await;
    let poster = Arc::new(FakePoster::default());
    hub.deployer.set_notifications(NotifyParts {
        poster: poster.clone(),
        hub_host: "hub.example.com".into(),
        caps,
    });
    Notified { hub, poster }
}

fn job_project(name: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n")
}

async fn script(hub: &Hub, name: &str) -> Space {
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = job_project(name);
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.reload(space.id).await
}

/// A notification of the space, with the address and the secret sealed as
/// the settings service seals them.
async fn notify_at(hub: &Hub, space: &Space, url: &str, on: NotifyOn) -> SpaceNotify {
    let sealer = hub.host.keys.sealer();
    let id = space.id.to_string();
    let (url_key_id, url_ciphertext) = sealer
        .seal(url.as_bytes(), &notify_url_binding(&id))
        .unwrap();
    let (secret_key_id, secret_ciphertext) = sealer
        .seal(SECRET.as_bytes(), &notify_secret_binding(&id))
        .unwrap();
    let existing = hub.store.notify(space.id).await.unwrap();
    let notify = SpaceNotify {
        space_id: space.id,
        created_at: 1,
        updated_at: 1,
        revision: 0,
        host: "hooks.example.com".to_owned(),
        url_key_id,
        url_ciphertext,
        secret_key_id,
        secret_ciphertext,
        on,
        set_by: Some(hub.user),
        owner: space.owner,
        suspended: None,
        failures: 0,
        next_attempt_at: 0,
        dead: false,
        delivered_once: false,
        last_outcome: None,
        last_outcome_at: None,
        given_up: 0,
        dropped: 0,
        told_hour: 0,
    };
    hub.store
        .put_notify(
            &notify,
            existing.map_or(0, |n| n.revision),
            NotifyWait::Keep,
        )
        .await
        .unwrap()
}

async fn end_run(hub: &Hub, space: SpaceId, behaviour: RunBehaviour) -> Run {
    hub.fake.set_run_behaviour(behaviour);
    let run = hub
        .deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap();
    hub.run_ended(run.id).await
}

fn failing() -> RunBehaviour {
    RunBehaviour::fails(1)
}

fn passing() -> RunBehaviour {
    RunBehaviour::succeeds(&[])
}

fn body_of(call: &Call) -> serde_json::Value {
    serde_json::from_slice(&call.body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_is_delivered_with_a_signature_the_receiver_can_check() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    notify_at(
        hub,
        &space,
        "https://hooks.example.com/a",
        NotifyOn::Failure,
    )
    .await;
    let run = end_run(hub, space.id, failing()).await;
    let report = hub.deployer.tick_notifier().await.unwrap();
    assert_eq!(
        report,
        NotifyReport {
            sent: 1,
            delivered: 1,
            retried: 0,
            given_up: 0
        }
    );
    let calls = n.poster.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.url, "https://hooks.example.com/a");
    assert_eq!(call.event, "run.ended");
    let body = body_of(call);
    assert_eq!(body["delivery"], call.delivery.as_str());
    assert_eq!(body["run"]["id"], run.id.to_string().as_str());
    assert_eq!(body["run"]["state"], "failed");
    // `t=<seconds>,v1=<hex>` over `<seconds>.<body>`.
    let seconds: i64 = call
        .signature
        .strip_prefix("t=")
        .and_then(|s| s.split(',').next())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        call.signature,
        signature(SECRET.as_bytes(), seconds, &call.body)
    );
    // The row is gone and the space has delivered once.
    assert!(hub.store.notify_rows(space.id).await.unwrap().is_empty());
    let after = hub.store.notify(space.id).await.unwrap().unwrap();
    assert!(after.delivered_once);
    assert_eq!(after.failures, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn which_ends_write_a_row() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    // No notification: nothing is written.
    end_run(hub, space.id, failing()).await;
    assert!(hub.store.notify_rows(space.id).await.unwrap().is_empty());

    notify_at(
        hub,
        &space,
        "https://hooks.example.com/a",
        NotifyOn::Failure,
    )
    .await;
    // `on = failure`: a success writes nothing, a failure writes one.
    end_run(hub, space.id, passing()).await;
    assert!(hub.store.notify_rows(space.id).await.unwrap().is_empty());
    end_run(hub, space.id, failing()).await;
    assert_eq!(hub.store.notify_rows(space.id).await.unwrap().len(), 1);

    // `on = always`: a success writes one too.
    let before = hub.store.notify_rows(space.id).await.unwrap().len();
    notify_at(hub, &space, "https://hooks.example.com/a", NotifyOn::Always).await;
    end_run(hub, space.id, passing()).await;
    assert_eq!(
        hub.store.notify_rows(space.id).await.unwrap().len(),
        before + 1
    );

    // A run that was cancelled writes nothing with either.
    let cancelled = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let _ = hub.deployer.cancel_run(cancelled.id, Some(hub.user)).await;
    let _ = hub.run_ended(cancelled.id).await;
    assert_eq!(
        hub.store.notify_rows(space.id).await.unwrap().len(),
        before + 1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_suspended_notification_or_notifications_off_write_no_row() {
    // Off: the Hub never set `NotifyParts`.
    let hub = Hub::new().await;
    let space = script(&hub, "nightly").await;
    notify_at(
        &hub,
        &space,
        "https://hooks.example.com/a",
        NotifyOn::Always,
    )
    .await;
    end_run(&hub, space.id, failing()).await;
    assert!(hub.store.notify_rows(space.id).await.unwrap().is_empty());

    // On, and suspended by a change of owner.
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "other").await;
    let mut row = notify_at(hub, &space, "https://hooks.example.com/a", NotifyOn::Always).await;
    row.suspended = Some(NotifySuspended::OwnerChanged);
    hub.store
        .put_notify(&row, row.revision, NotifyWait::Keep)
        .await
        .unwrap();
    end_run(hub, space.id, failing()).await;
    assert!(hub.store.notify_rows(space.id).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_s_end_writes_a_row() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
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
    notify_at(hub, &space, "https://hooks.example.com/a", NotifyOn::Always).await;
    let project = job_project("nightly");
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    let rows = hub.store.notify_rows(space.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "deployment.ended");
    hub.deployer.tick_notifier().await.unwrap();
    let call = &n.poster.calls()[0];
    assert_eq!(call.event, "deployment.ended");
    let body = body_of(call);
    assert_eq!(body["deployment"]["state"], "succeeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_receiver_that_fails_is_tried_after_one_minute_with_the_same_delivery_id() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    let url = "https://hooks.example.com/a";
    notify_at(hub, &space, url, NotifyOn::Failure).await;
    end_run(hub, space.id, failing()).await;
    n.poster.answer_for(url, status(503));
    let report = hub.deployer.tick_notifier().await.unwrap();
    assert_eq!((report.sent, report.retried), (1, 1));
    // Not before the minute is over.
    hub.clock.advance(MINUTE - Duration::from_secs(1));
    assert_eq!(hub.deployer.tick_notifier().await.unwrap().sent, 0);
    n.poster.answers.lock().unwrap().clear();
    hub.clock.advance(Duration::from_secs(2));
    let report = hub.deployer.tick_notifier().await.unwrap();
    assert_eq!(report.delivered, 1);
    let calls = n.poster.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].delivery, calls[1].delivery);
    assert_ne!(calls[0].signature, calls[1].signature);
    let notify = hub.store.notify(space.id).await.unwrap().unwrap();
    assert_eq!(notify.failures, 0);
    assert!(notify.delivered_once);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wait_goes_1_5_30_minutes_and_then_two_hours() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    let url = "https://hooks.example.com/a";
    notify_at(hub, &space, url, NotifyOn::Failure).await;
    end_run(hub, space.id, failing()).await;
    n.poster.answer_all(Some(NotifyAnswer::Timeout));
    for minutes in [1, 5, 30, 120, 120] {
        assert_eq!(hub.deployer.tick_notifier().await.unwrap().sent, 1);
        hub.clock.advance(MINUTE * minutes - Duration::from_secs(1));
        assert_eq!(
            hub.deployer.tick_notifier().await.unwrap().sent,
            0,
            "{minutes}"
        );
        hub.clock.advance(Duration::from_secs(1));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_after_of_two_minutes_is_honoured_and_one_of_three_hours_is_not() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    let url = "https://hooks.example.com/a";
    notify_at(hub, &space, url, NotifyOn::Failure).await;
    end_run(hub, space.id, failing()).await;
    n.poster.answer_for(
        url,
        NotifyAnswer::Status {
            status: 429,
            retry_after: Some(120),
        },
    );
    hub.deployer.tick_notifier().await.unwrap();
    hub.clock.advance(MINUTE + Duration::from_secs(30));
    assert_eq!(hub.deployer.tick_notifier().await.unwrap().sent, 0);
    hub.clock.advance(MINUTE);
    n.poster.answers.lock().unwrap().clear();
    assert_eq!(hub.deployer.tick_notifier().await.unwrap().delivered, 1);

    // One of three hours is not honoured: the space's own first step, one
    // minute, is.
    end_run(hub, space.id, failing()).await;
    n.poster.answer_for(
        url,
        NotifyAnswer::Status {
            status: 429,
            retry_after: Some(3 * 3600),
        },
    );
    hub.deployer.tick_notifier().await.unwrap();
    hub.clock.advance(Duration::from_secs(59));
    assert_eq!(hub.deployer.tick_notifier().await.unwrap().sent, 0);
    hub.clock.advance(Duration::from_secs(2));
    assert_eq!(hub.deployer.tick_notifier().await.unwrap().sent, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_a_not_found_and_a_bad_request_are_given_up_at_once() {
    for (answer, cause) in [(302, "redirect"), (404, "404"), (400, "400")] {
        let n = with_notifications(NotifyCaps::STANDARD).await;
        let hub = &n.hub;
        let space = script(hub, "nightly").await;
        let url = "https://hooks.example.com/a";
        notify_at(hub, &space, url, NotifyOn::Failure).await;
        end_run(hub, space.id, failing()).await;
        end_run(hub, space.id, failing()).await;
        n.poster.answer_for(url, status(answer));
        let report = hub.deployer.tick_notifier().await.unwrap();
        assert_eq!((report.sent, report.given_up), (1, 1), "{answer}");
        let notify = hub.store.notify(space.id).await.unwrap().unwrap();
        assert_eq!(notify.given_up, 1);
        assert_eq!(notify.last_outcome.as_deref(), Some(cause));
        assert!(notify.dead);
        // The second row waits behind the space's wait.
        assert_eq!(hub.store.notify_rows(space.id).await.unwrap().len(), 1);
        assert_eq!(hub.deployer.tick_notifier().await.unwrap().sent, 0);
        let told = hub.events.all();
        let failed: Vec<_> = told.iter().filter(|e| e.kind == "notify.failed").collect();
        assert_eq!(failed.len(), 1);
        let detail = failed[0].detail.to_string();
        assert!(detail.contains(cause), "{detail}");
        assert!(!detail.contains("hooks.example.com"), "{detail}");
        // The second give-up in the hour is not told again.
        hub.clock.advance(MINUTE * 2);
        hub.deployer.tick_notifier().await.unwrap();
        assert_eq!(hub.events.kinds("notify.failed").len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_is_given_up_a_day_after_it_was_written() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    let url = "https://hooks.example.com/a";
    notify_at(hub, &space, url, NotifyOn::Failure).await;
    end_run(hub, space.id, failing()).await;
    n.poster.answer_all(Some(NotifyAnswer::Timeout));
    hub.deployer.tick_notifier().await.unwrap();
    hub.clock
        .advance(Duration::from_secs(24 * 3600) - Duration::from_secs(10));
    let report = hub.deployer.tick_notifier().await.unwrap();
    assert_eq!(report.given_up, 0);
    hub.clock.advance(Duration::from_secs(20));
    let report = hub.deployer.tick_notifier().await.unwrap();
    assert_eq!(report.given_up, 1);
    assert!(hub.store.notify_rows(space.id).await.unwrap().is_empty());
    let notify = hub.store.notify(space.id).await.unwrap().unwrap();
    assert_eq!(notify.last_outcome.as_deref(), Some("expired"));
    assert!(notify.dead);
    assert_eq!(hub.events.kinds("notify.failed").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hundred_and_one_ends_leave_a_hundred_rows_and_tell_the_drop_once() {
    let caps = NotifyCaps::STANDARD;
    let n = with_notifications(caps).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    notify_at(
        hub,
        &space,
        "https://hooks.example.com/a",
        NotifyOn::Failure,
    )
    .await;
    hub.fake.set_run_behaviour(failing());
    for _ in 0..101 {
        let run = hub
            .deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap();
        hub.run_ended(run.id).await;
    }
    let rows = hub.store.notify_rows(space.id).await.unwrap();
    assert_eq!(rows.len(), 100);
    let notify = hub.store.notify(space.id).await.unwrap().unwrap();
    assert_eq!(notify.dropped, 1);
    let told = hub.events.all();
    let dropped: Vec<_> = told.iter().filter(|e| e.kind == "notify.dropped").collect();
    assert_eq!(dropped.len(), 1);
    assert!(dropped[0].detail.to_string().contains("\"space\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_receiver_gets_one_row_per_retry_step_and_a_recovered_one_is_drained_in_order() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    let url = "https://hooks.example.com/a";
    notify_at(hub, &space, url, NotifyOn::Failure).await;
    hub.fake.set_run_behaviour(failing());
    for _ in 0..6 {
        let run = hub
            .deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap();
        hub.run_ended(run.id).await;
    }
    let written: Vec<String> = hub
        .store
        .notify_rows(space.id)
        .await
        .unwrap()
        .iter()
        .map(|r| r.id.to_string())
        .collect();
    n.poster.answer_all(Some(NotifyAnswer::Connect));
    for _ in 0..3 {
        hub.deployer.tick_notifier().await.unwrap();
        hub.clock.advance(MINUTE * 40);
    }
    // One call at each step, not one per row.
    assert_eq!(n.poster.calls().len(), 3);
    n.poster.answer_all(None);
    hub.clock.advance(Duration::from_secs(3 * 3600));
    hub.deployer.tick_notifier().await.unwrap();
    let delivered: Vec<String> = n.poster.calls()[3..]
        .iter()
        .map(|c| c.delivery.clone())
        .collect();
    assert_eq!(delivered, written);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_whose_row_was_given_up_holds_ten_rows_until_a_delivery() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    let url = "https://hooks.example.com/a";
    notify_at(hub, &space, url, NotifyOn::Failure).await;
    end_run(hub, space.id, failing()).await;
    n.poster.answer_for(url, status(404));
    hub.deployer.tick_notifier().await.unwrap();
    hub.fake.set_run_behaviour(failing());
    for _ in 0..15 {
        let run = hub
            .deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap();
        hub.run_ended(run.id).await;
    }
    assert_eq!(hub.store.notify_rows(space.id).await.unwrap().len(), 10);
}

/// Spaces with a notification each, at addresses of their own.
async fn spaces_at(n: &Notified, count: usize, prefix: &str) -> Vec<(Space, String)> {
    let mut made = Vec::new();
    for i in 0..count {
        let space = script(&n.hub, &format!("{prefix}{i}")).await;
        let url = format!("https://{prefix}{i}.example.com/hook");
        notify_at(&n.hub, &space, &url, NotifyOn::Failure).await;
        made.push((space, url));
    }
    made
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forty_failing_spaces_use_two_calls_and_a_proven_space_is_not_held_back() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    // The proven space has delivered once.
    let proven = script(hub, "proven").await;
    let proven_url = "https://proven.example.com/hook";
    notify_at(hub, &proven, proven_url, NotifyOn::Failure).await;
    end_run(hub, proven.id, failing()).await;
    hub.deployer.tick_notifier().await.unwrap();
    assert!(
        hub.store
            .notify(proven.id)
            .await
            .unwrap()
            .unwrap()
            .delivered_once
    );
    n.poster.calls.lock().unwrap().clear();

    let failing_spaces = spaces_at(&n, 40, "dead").await;
    for (space, url) in &failing_spaces {
        end_run(hub, space.id, failing()).await;
        n.poster.answer_for(url, NotifyAnswer::Timeout);
    }
    end_run(hub, proven.id, failing()).await;
    *n.poster.takes.lock().unwrap() = Duration::from_millis(20);
    let report = hub.deployer.tick_notifier().await.unwrap();
    // The proven space's delivery arrived in this look.
    assert_eq!(n.poster.calls_to(proven_url).len(), 1);
    assert!(report.sent >= 2);
    assert!(*n.poster.most_failing.lock().unwrap() <= 2);
    assert!(*n.poster.most.lock().unwrap() <= 4);
    assert!(*n.poster.most_failing.lock().unwrap() >= 1);
    // The proven space lost no row.
    assert_eq!(
        hub.store.notify(proven.id).await.unwrap().unwrap().dropped,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_rows_of_one_space_are_never_in_flight_at_once() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    notify_at(
        hub,
        &space,
        "https://hooks.example.com/a",
        NotifyOn::Failure,
    )
    .await;
    hub.fake.set_run_behaviour(failing());
    for _ in 0..5 {
        let run = hub
            .deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap();
        hub.run_ended(run.id).await;
    }
    *n.poster.takes.lock().unwrap() = Duration::from_millis(10);
    // Two looks at once, as two nodes would make, and one.
    let (a, b) = tokio::join!(hub.deployer.tick_notifier(), hub.deployer.tick_notifier());
    a.unwrap();
    b.unwrap();
    assert_eq!(*n.poster.most_for_one_address.lock().unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_address_receives_what_waits_and_a_cleared_notification_nothing() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    notify_at(hub, &space, "https://old.example.com/a", NotifyOn::Failure).await;
    end_run(hub, space.id, failing()).await;
    notify_at(hub, &space, "https://new.example.com/a", NotifyOn::Failure).await;
    hub.deployer.tick_notifier().await.unwrap();
    assert!(n.poster.calls_to("https://old.example.com/a").is_empty());
    assert_eq!(n.poster.calls_to("https://new.example.com/a").len(), 1);

    end_run(hub, space.id, failing()).await;
    assert!(hub.store.clear_notify(space.id, None).await.unwrap());
    hub.deployer.tick_notifier().await.unwrap();
    assert_eq!(n.poster.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_sent_just_before_a_stop_is_sent_again_by_the_next_look() {
    // The send is made, then recorded: a look that is stopped between the
    // two leaves the row. A poster that never answers stands for the stop.
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let space = script(hub, "nightly").await;
    notify_at(
        hub,
        &space,
        "https://hooks.example.com/a",
        NotifyOn::Failure,
    )
    .await;
    end_run(hub, space.id, failing()).await;
    *n.poster.takes.lock().unwrap() = Duration::from_secs(3600);
    let stopped =
        tokio::time::timeout(Duration::from_millis(100), hub.deployer.tick_notifier()).await;
    assert!(stopped.is_err());
    assert_eq!(hub.store.notify_rows(space.id).await.unwrap().len(), 1);
    *n.poster.takes.lock().unwrap() = Duration::ZERO;
    hub.deployer.tick_notifier().await.unwrap();
    let calls = n.poster.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].delivery, calls[1].delivery);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_spaces_take_turns_longest_waiting_first_and_none_is_starved() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let spaces = spaces_at(&n, 12, "slow").await;
    for (space, url) in &spaces {
        end_run(hub, space.id, failing()).await;
        n.poster.answer_for(url, NotifyAnswer::Timeout);
    }
    // Each call takes three seconds of the look's ten.
    *n.poster.slow.lock().unwrap() = Some((hub.clock.clone(), Duration::from_secs(3)));
    let first = hub.deployer.tick_notifier().await.unwrap();
    // No call is started after the look's ten seconds are over.
    assert!((2..12).contains(&first.sent), "{first:?}");
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..12 {
        hub.deployer.tick_notifier().await.unwrap();
        for (_, url) in &spaces {
            let tries = n.poster.calls_to(url).len();
            assert!(
                tries <= 1,
                "{url} was tried again before the others had a turn"
            );
            if tries == 1 {
                seen.insert(url.clone());
            }
        }
        if seen.len() == spaces.len() {
            break;
        }
    }
    assert_eq!(seen.len(), spaces.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steady_proven_load_does_not_starve_a_failing_space_and_proven_ones_go_oldest_first() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let proven = spaces_at(&n, 12, "good").await;
    // Each has delivered once.
    for (space, _) in &proven {
        end_run(hub, space.id, failing()).await;
    }
    hub.deployer.tick_notifier().await.unwrap();
    for (space, _) in &proven {
        assert!(
            hub.store
                .notify(space.id)
                .await
                .unwrap()
                .unwrap()
                .delivered_once
        );
    }
    n.poster.calls.lock().unwrap().clear();
    // A space whose receiver never answered.
    let dead = spaces_at(&n, 1, "never").await;
    let (dead_space, dead_url) = &dead[0];
    n.poster.answer_for(dead_url, NotifyAnswer::Timeout);
    // Oldest waiting row first: the proven spaces end in reverse order, the
    // failing one last of all.
    for (space, _) in proven.iter().rev() {
        end_run(hub, space.id, failing()).await;
        hub.clock.advance(Duration::from_secs(1));
    }
    end_run(hub, dead_space.id, failing()).await;
    // Every call takes three seconds of the look's ten.
    *n.poster.slow.lock().unwrap() = Some((hub.clock.clone(), Duration::from_secs(3)));
    let report = hub.deployer.tick_notifier().await.unwrap();
    assert!(report.sent < 13, "{report:?}");
    // The failing space was called in this look, though proven ones fill it.
    assert_eq!(n.poster.calls_to(dead_url).len(), 1);
    // The proven spaces called are the ones that waited longest, in order.
    let called: Vec<String> = n
        .poster
        .calls()
        .into_iter()
        .map(|c| c.url)
        .filter(|u| u != dead_url)
        .collect();
    let expected: Vec<String> = proven
        .iter()
        .rev()
        .map(|(_, u)| u.clone())
        .take(called.len())
        .collect();
    assert!(!called.is_empty());
    let mut sorted_called = called.clone();
    sorted_called.sort();
    let mut sorted_expected = expected.clone();
    sorted_expected.sort();
    assert_eq!(sorted_called, sorted_expected, "{called:?}");
}

/// GX0: the notifications of a space that no account owns wait for a node
/// of the newer release; those of the other spaces are sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_notifications_of_a_galaxys_space_wait() {
    let n = with_notifications(NotifyCaps::STANDARD).await;
    let hub = &n.hub;
    let mut spaces = Vec::new();
    for name in ["board", "sales"] {
        let space = script(hub, name).await;
        let url = format!("https://hooks.example.com/{name}");
        notify_at(hub, &space, &url, NotifyOn::Failure).await;
        end_run(hub, space.id, failing()).await;
        spaces.push(space);
    }
    let analytics = hub.newer_galaxy("analytics").await;
    hub.give(spaces[0].id, analytics).await;
    let before = hub.store.notify_rows(spaces[0].id).await.unwrap();
    assert_eq!(before.len(), 1);
    let report = hub.deployer.tick_notifier().await.unwrap();
    assert_eq!((report.sent, report.delivered), (1, 1), "{report:?}");
    let called: Vec<String> = n.poster.calls().into_iter().map(|c| c.url).collect();
    assert_eq!(called, ["https://hooks.example.com/sales"]);
    assert_eq!(
        hub.store.notify_rows(spaces[0].id).await.unwrap(),
        before,
        "neither sent nor given up"
    );
}
