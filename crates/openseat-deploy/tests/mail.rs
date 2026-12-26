//! Mail about runs: settings, which runs write the outbox, and how the
//! outbox is sent, limited, tried again and given up. The sender and the
//! recipients are fakes; the clock is the test's.

mod common;

use common::*;
use openseat_deploy::outbox::backoff;
use openseat_deploy::{Compose, MailParts};
use openseat_dispatch::FakeClock;
use openseat_exec::fake::{FakeOutput, RunBehaviour};
use openseat_store::model::{OutboxRow, Run, Space};
use openseat_store::repo::{MailRepo, RunRepo, SpaceRepo};
use openseat_types::api::mail::SetMailSettings;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::ErrorCode;
use openseat_types::id::{RunId, SpaceId, UserId};
use openseat_types::mail::{
    Address, MailFacts, MailMessage, MailReason, MailResult, MailRole, Recipient, SendError,
};
use openseat_types::ports::{MailSender, PortFuture, Recipients};
use openseat_types::spec::RunEnd;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MINUTE: Duration = Duration::from_secs(60);

/// How the fake server answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Accept,
    ForNow,
    ForGood,
    Down,
    /// Never answers, as a Hub that stops while it sends.
    Hang,
}

#[derive(Default)]
struct FakeSender {
    sent: Mutex<Vec<MailMessage>>,
    tries: Mutex<Vec<String>>,
    answers: Mutex<BTreeMap<String, Answer>>,
    all: Mutex<Option<Answer>>,
    /// Moves the clock by this much on each mail, as a slow server takes
    /// time.
    slow: Mutex<Option<(FakeClock, Duration)>>,
}

impl FakeSender {
    fn sent_to(&self) -> Vec<String> {
        let sent = self.sent.lock().unwrap();
        sent.iter().map(|m| m.to.as_str().to_owned()).collect()
    }

    fn answer_all(&self, answer: Option<Answer>) {
        *self.all.lock().unwrap() = answer;
    }

    fn tries(&self) -> usize {
        self.tries.lock().unwrap().len()
    }
}

impl MailSender for FakeSender {
    fn send<'a>(&'a self, message: &'a MailMessage) -> PortFuture<'a, Result<String, SendError>> {
        Box::pin(async move {
            let to = message.to.as_str().to_owned();
            self.tries.lock().unwrap().push(to.clone());
            if let Some((clock, by)) = self.slow.lock().unwrap().clone() {
                clock.advance(by);
            }
            let answer = (*self.all.lock().unwrap())
                .or_else(|| self.answers.lock().unwrap().get(&to).copied())
                .unwrap_or(Answer::Accept);
            let error = |for_good, server| SendError {
                for_good,
                server,
                message: "refused".into(),
            };
            match answer {
                Answer::Accept => {
                    self.sent.lock().unwrap().push(message.clone());
                    Ok("250 queued".into())
                }
                Answer::ForNow => Err(error(false, false)),
                Answer::ForGood => Err(error(true, false)),
                Answer::Down => Err(error(false, true)),
                Answer::Hang => std::future::pending().await,
            }
        })
    }
}

#[derive(Default)]
struct FakeRecipients {
    roles: Mutex<BTreeMap<MailRole, Vec<String>>>,
    off: Mutex<BTreeSet<String>>,
    /// Every look-up fails, as with a database that cannot be read.
    broken: Mutex<bool>,
}

impl FakeRecipients {
    fn set(&self, role: MailRole, addresses: &[&str]) {
        self.roles
            .lock()
            .unwrap()
            .insert(role, addresses.iter().map(|a| (*a).to_owned()).collect());
    }
}

impl Recipients for FakeRecipients {
    fn resolve<'a>(
        &'a self,
        _space: SpaceId,
        role: MailRole,
    ) -> PortFuture<'a, openseat_types::Result<Vec<Recipient>>> {
        let found = self
            .roles
            .lock()
            .unwrap()
            .get(&role)
            .cloned()
            .unwrap_or_default();
        let broken = *self.broken.lock().unwrap();
        Box::pin(async move {
            if broken {
                return Err(openseat_types::Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    "the database cannot be read",
                ));
            }
            Ok(found
                .iter()
                .map(|a| Recipient {
                    user: UserId::new(),
                    address: Address::parse(a).unwrap(),
                })
                .collect())
        })
    }

    fn wants_mail<'a>(
        &'a self,
        address: &'a Address,
    ) -> PortFuture<'a, openseat_types::Result<bool>> {
        let off = self.off.lock().unwrap().contains(&address.key());
        Box::pin(async move { Ok(!off) })
    }
}

struct Mail {
    hub: Hub,
    sender: Arc<FakeSender>,
    recipients: Arc<FakeRecipients>,
    facts: Arc<Mutex<Vec<MailFacts>>>,
}

async fn with_mail(per_space: u32, per_hour: u32) -> Mail {
    let hub = Hub::new().await;
    let sender = Arc::new(FakeSender::default());
    let recipients = Arc::new(FakeRecipients::default());
    let facts = Arc::new(Mutex::new(Vec::new()));
    let seen = facts.clone();
    let compose: Compose = Arc::new(move |f: &MailFacts| {
        seen.lock().unwrap().push(f.clone());
        MailMessage {
            to: f.to.clone(),
            subject: format!("{}: run {}", f.space, f.result.as_str()),
            body: String::new(),
        }
    });
    hub.deployer.set_mail(MailParts {
        sender: sender.clone(),
        recipients: recipients.clone(),
        compose,
        compose_follow: Arc::new(openseat_mail_stand_in),
        hub_host: "hub.example.com".into(),
        allowed_domains: vec!["example.com".into(), "example.test".into()],
        per_space_per_hour: per_space,
        per_hour,
    });
    Mail {
        hub,
        sender,
        recipients,
        facts,
    }
}

fn openseat_mail_stand_in(f: &openseat_types::mail::FollowMailFacts) -> MailMessage {
    MailMessage {
        to: f.to.clone(),
        subject: format!("{}: commit {}", f.space, f.commit),
        body: String::new(),
    }
}

fn job_project(name: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n\n{more}")
}

async fn script(hub: &Hub, name: &str, more: &str) -> Space {
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = job_project(name, more);
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.reload(space.id).await
}

/// Sets the lists with the revision just read.
async fn set_lists(
    hub: &Hub,
    space: SpaceId,
    wanted: &SetMailSettings,
) -> openseat_types::Result<openseat_types::api::mail::MailSettings> {
    let revision = hub.deployer.mail_settings(space).await?.revision;
    hub.deployer
        .set_mail_settings(space, hub.user, revision, wanted)
        .await
}

fn lists(success: &[&str], failure: &[&str]) -> SetMailSettings {
    SetMailSettings {
        on_success: success.iter().map(|s| (*s).to_owned()).collect(),
        on_failure: failure.iter().map(|s| (*s).to_owned()).collect(),
    }
}

async fn ended(hub: &Hub, id: RunId) -> Run {
    hub.run_ended(id).await
}

async fn run_once(hub: &Hub, space: SpaceId, behaviour: RunBehaviour) -> Run {
    hub.fake.set_run_behaviour(behaviour);
    let run = hub
        .deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap();
    ended(hub, run.id).await
}

async fn outbox(hub: &Hub, run: RunId) -> Vec<OutboxRow> {
    hub.store.mail_of_run(run).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_need_mail_on_a_job_and_allowed_addresses() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    let refused = set_lists(&hub, space.id, &lists(&["owner"], &[]))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::MailNotConfigured);

    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    let space = script(hub, "nightly", "").await;
    let set = |l: SetMailSettings| async move { set_lists(hub, space.id, &l).await };
    for (list, code) in [
        (vec!["x@other.org"], ErrorCode::MailRecipientNotAllowed),
        (
            vec!["x@sub.example.com"],
            ErrorCode::MailRecipientNotAllowed,
        ),
        (
            vec!["x@example.com\nBcc: y@example.com"],
            ErrorCode::MailInvalid,
        ),
        (vec!["Bob <x@example.com>"], ErrorCode::MailInvalid),
        (vec!["\"x\"@example.com"], ErrorCode::MailInvalid),
        (vec!["x@y@example.com"], ErrorCode::MailInvalid),
        (vec!["everyone"], ErrorCode::MailInvalid),
    ] {
        let error = set(lists(&list, &[])).await.unwrap_err();
        assert_eq!(error.code, code, "{list:?}");
    }
    let many: Vec<String> = (0..21).map(|i| format!("u{i}@example.com")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert_eq!(
        set(lists(&many, &[])).await.unwrap_err().code,
        ErrorCode::MailInvalid
    );

    let view = set(lists(
        &["viewers", "Finance@Example.com", "viewers"],
        &["owner"],
    ))
    .await
    .unwrap();
    assert_eq!(view.on_success, ["viewers", "Finance@example.com"]);
    assert_eq!(view.on_failure, ["owner"]);
    assert_eq!(view.set_by.as_deref(), Some("alice"));
    assert_eq!(hub.deployer.mail_settings(space.id).await.unwrap(), view);
    assert_eq!(hub.events.kinds("space.mail_changed").len(), 1);

    // A service has no runs to mail about.
    let service = hub
        .deployer
        .ensure_space(&"web".parse().unwrap(), "fastapi", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let error = set_lists(hub, service.id, &lists(&["owner"], &[]))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::MailNotJob);

    // A change made with a revision read before another change is
    // refused, and changes nothing.
    let stale = view.revision;
    set(lists(&["owner"], &["owner"])).await.unwrap();
    let error = hub
        .deployer
        .set_mail_settings(space.id, hub.user, stale, &lists(&[], &["viewers"]))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictRevision);
    assert_eq!(
        hub.deployer
            .mail_settings(space.id)
            .await
            .unwrap()
            .on_failure,
        ["owner"]
    );

    // Two empty lists remove them.
    let view = set(lists(&[], &[])).await.unwrap();
    assert!(view.on_success.is_empty() && view.set_by.is_none());
    assert_eq!(view.revision, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_outbox_is_written_with_the_last_end_of_a_run_only() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    let space = script(hub, "nightly", "[job]\nretries = 1\n").await;
    set_lists(hub, space.id, &lists(&["viewers"], &["owner"]))
        .await
        .unwrap();

    let ok = run_once(hub, space.id, RunBehaviour::succeeds(&[])).await;
    let rows = outbox(hub, ok.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entry, "viewers");
    assert_eq!(rows[0].result, RunState::Succeeded);

    // A run that will be tried again writes nothing; its retry does.
    let first = run_once(hub, space.id, RunBehaviour::fails(1)).await;
    assert!(outbox(hub, first.id).await.is_empty());
    let retry = hub
        .store
        .list_runs(space.id, None, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.retry_of == Some(first.id))
        .unwrap();
    hub.clock.advance(Duration::from_secs(30));
    let retry = ended(hub, retry.id).await;
    assert_eq!(retry.state, RunState::Failed);
    let rows = outbox(hub, retry.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entry, "owner");

    // A run that timed out is not tried again, and mails at once.
    let timed_out = run_once(
        hub,
        space.id,
        RunBehaviour::Ends {
            end: RunEnd::TimedOut,
            exit_code: None,
            output: FakeOutput::Files(Vec::new()),
        },
    )
    .await;
    assert_eq!(
        outbox(hub, timed_out.id).await[0].result,
        RunState::TimedOut
    );

    // A cancelled run mails nobody.
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.deployer
        .cancel_run(run.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(ended(hub, run.id).await.state, RunState::Cancelled);
    assert!(outbox(hub, run.id).await.is_empty());

    // The run's result does not wait on mail: it is complete already,
    // and nothing has been sent.
    assert!(mail.sender.sent_to().is_empty());
}

/// A space with the given lists and one run that ended as `behaviour`.
async fn mailed_run(mail: &Mail, success: &[&str], failure: &[&str], ok: bool) -> (Space, Run) {
    let hub = &mail.hub;
    let space = match hub.store.space_by_name("nightly").await {
        Ok(Some(space)) => space,
        _ => script(hub, "nightly", "").await,
    };
    set_lists(hub, space.id, &lists(success, failure))
        .await
        .unwrap();
    let behaviour = if ok {
        RunBehaviour::succeeds(&[])
    } else {
        RunBehaviour::fails(1)
    };
    let run = run_once(hub, space.id, behaviour).await;
    (space, run)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_person_is_mailed_once_in_order_and_addresses_are_checked_again() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.recipients
        .set(MailRole::Collaborators, &["carl@example.com"]);
    mail.recipients.set(
        MailRole::Viewers,
        &["vera@example.com", "OLGA@example.com", "carl@example.com"],
    );
    mail.recipients
        .off
        .lock()
        .unwrap()
        .insert("quiet@example.com".into());
    let (space, run) = mailed_run(
        &mail,
        &[
            "viewers",
            "finance@example.com",
            "quiet@example.com",
            "collaborators",
            "owner",
        ],
        &[],
        true,
    )
    .await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(report.sent, 4);
    assert_eq!(
        mail.sender.sent_to(),
        [
            "olga@example.com",
            "carl@example.com",
            "finance@example.com",
            "vera@example.com"
        ]
    );
    assert!(outbox(hub, run.id).await.is_empty());
    let facts = mail.facts.lock().unwrap().clone();
    assert_eq!(facts[0].why, MailReason::Role(MailRole::Owner));
    assert_eq!(facts[2].why, MailReason::Listed);
    assert_eq!(facts[0].run, run.id);
    assert_eq!(facts[0].space, "nightly");
    // The generated address, whatever the space's primary one.
    assert!(facts[0].url.contains("nightly"), "{}", facts[0].url);

    let _ = space;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_address_whose_domain_was_removed_is_not_mailed() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    let (space, run) = mailed_run(&mail, &["finance@example.com"], &[], true).await;
    assert_eq!(outbox(hub, run.id).await.len(), 1);
    // A second Hub process with another allowed list, on the same data.
    let other = Hub::on(clone_host(hub), config());
    other.deployer.set_mail(MailParts {
        sender: mail.sender.clone(),
        recipients: mail.recipients.clone(),
        compose: Arc::new(|f: &MailFacts| MailMessage {
            to: f.to.clone(),
            subject: String::new(),
            body: String::new(),
        }),
        compose_follow: Arc::new(openseat_mail_stand_in),
        hub_host: "hub.example.com".into(),
        allowed_domains: vec!["example.org".into()],
        per_space_per_hour: 200,
        per_hour: 2000,
    });
    other.deployer.tick_outbox().await.unwrap();
    assert!(mail.sender.sent_to().is_empty());
    assert!(outbox(hub, run.id).await.is_empty());
    let _ = space;
}

fn clone_host(hub: &Hub) -> Host {
    Host {
        dir: hub.host.dir.clone(),
        layout: hub.host.layout.clone(),
        store: hub.host.store.clone(),
        at: hub.host.at.clone(),
        fake: hub.host.fake.clone(),
        backend: hub.host.backend.clone(),
        clock: hub.host.clock.clone(),
        keys: hub.host.keys.clone(),
        user: hub.host.user,
        registry: hub.host.registry.clone(),
        dispatch: hub.host.dispatch.clone(),
        allow_public: hub.host.allow_public,
        visibility_check: hub.host.visibility_check.clone(),
        deploy_check: hub.host.deploy_check.clone(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limits_drop_the_rest_but_never_the_owner_s_failure_mail() {
    let mail = with_mail(3, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    let viewers = [
        "v1@example.com",
        "v2@example.com",
        "v3@example.com",
        "v4@example.com",
        "v5@example.com",
    ];
    mail.recipients.set(MailRole::Viewers, &viewers);
    let (space, run) = mailed_run(&mail, &["viewers"], &["viewers", "owner"], false).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped), (4, 2), "{report:?}");
    assert_eq!(
        mail.sender.sent_to(),
        [
            "olga@example.com",
            "v1@example.com",
            "v2@example.com",
            "v3@example.com"
        ]
    );
    let limited = hub.events.last("mail.rate_limited").unwrap();
    assert_eq!(limited.space_id, Some(space.id));
    assert_eq!(limited.detail["dropped"], 2);
    assert_eq!(limited.detail["run"], run.id.to_string());

    // A second failed run in the same hour still mails the owner, and
    // nobody else; no second event.
    let second = run_once(hub, space.id, RunBehaviour::fails(1)).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped), (1, 5), "{report:?}");
    assert_eq!(mail.sender.sent_to().last().unwrap(), "olga@example.com");
    assert_eq!(hub.events.kinds("mail.rate_limited").len(), 1);
    assert!(outbox(hub, second.id).await.is_empty());

    // The next hour starts afresh.
    hub.clock.advance(Duration::from_secs(3600));
    run_once(hub, space.id, RunBehaviour::fails(1)).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped), (4, 2), "{report:?}");
    assert_eq!(hub.events.kinds("mail.rate_limited").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_s_limit_leaves_the_owner_s_failure_mail_out() {
    let mail = with_mail(200, 2).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.recipients
        .set(MailRole::Viewers, &["v1@example.com", "v2@example.com"]);
    mailed_run(&mail, &[], &["owner", "viewers"], false).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped), (3, 0), "{report:?}");
    assert_eq!(
        mail.sender.sent_to(),
        ["olga@example.com", "v1@example.com", "v2@example.com"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_refused_for_now_is_tried_again_then_given_up_after_a_day() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.sender.answer_all(Some(Answer::ForNow));
    let (space, run) = mailed_run(&mail, &["owner"], &[], true).await;
    // The run's record is complete at once.
    assert_eq!(
        hub.store.run(run.id).await.unwrap().unwrap().state,
        RunState::Succeeded
    );

    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.tries(), 1);
    // Not before a minute, then after 5 and 30 more.
    for (wait, tries) in [(1, 2), (5, 3), (30, 4)] {
        hub.clock.advance(MINUTE * wait - Duration::from_secs(1));
        hub.deployer.tick_outbox().await.unwrap();
        assert_eq!(mail.sender.tries(), tries - 1, "after {wait} minutes");
        hub.clock.advance(Duration::from_secs(1));
        hub.deployer.tick_outbox().await.unwrap();
        assert_eq!(mail.sender.tries(), tries, "after {wait} minutes");
    }
    // Then every 2 hours, until the row is a day old.
    hub.clock.advance(MINUTE * 119);
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.tries(), 4);
    hub.clock.advance(MINUTE);
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.tries(), 5);
    assert!(hub.events.kinds("mail.send_failed").is_empty());
    for _ in 0..12 {
        hub.clock.advance(MINUTE * 120);
        hub.deployer.tick_outbox().await.unwrap();
    }
    assert!(outbox(hub, run.id).await.is_empty());
    let failed = hub.events.kinds("mail.send_failed");
    assert_eq!(failed.len(), 1);
    let event = hub.events.last("mail.send_failed").unwrap();
    assert_eq!(event.space_id, Some(space.id));
    assert_eq!(event.detail["run"], run.id.to_string());
    assert_eq!(event.detail["given_up"], 1);
    assert!(!event.detail.to_string().contains('@'));
    assert!(mail.sender.sent_to().is_empty());
    assert_eq!(backoff(1), 60_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_refused_for_good_is_tried_once_and_a_down_server_holds_the_rest() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.recipients
        .set(MailRole::Viewers, &["v1@example.com", "v2@example.com"]);
    mail.sender
        .answers
        .lock()
        .unwrap()
        .insert("olga@example.com".into(), Answer::ForGood);
    let (_, run) = mailed_run(&mail, &["owner", "viewers"], &[], true).await;
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.tries(), 3);
    assert_eq!(mail.sender.sent_to(), ["v1@example.com", "v2@example.com"]);
    assert!(outbox(hub, run.id).await.is_empty());
    assert_eq!(hub.events.kinds("mail.send_failed").len(), 1);

    // A server that cannot be reached: one try, the others wait without
    // being tried, and nobody is mailed twice once it is back.
    mail.sender.answer_all(Some(Answer::Down));
    let (_, run) = mailed_run(&mail, &["viewers", "owner"], &[], true).await;
    mail.sender
        .answers
        .lock()
        .unwrap()
        .insert("v1@example.com".into(), Answer::Accept);
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.tries(), 4);
    assert_eq!(outbox(hub, run.id).await.len(), 2);
    mail.sender.answer_all(None);
    hub.clock.advance(MINUTE);
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(
        mail.sender.sent_to()[2..],
        ["v1@example.com", "v2@example.com"]
    );
    assert!(outbox(hub, run.id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_mailed_before_a_failure_is_not_mailed_again() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.recipients
        .set(MailRole::Viewers, &["v1@example.com", "olga@example.com"]);
    mail.sender
        .answers
        .lock()
        .unwrap()
        .insert("v1@example.com".into(), Answer::ForNow);
    let (_, run) = mailed_run(&mail, &["viewers", "owner"], &[], true).await;
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.sent_to(), ["olga@example.com"]);
    let left = outbox(hub, run.id).await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].done, ["olga@example.com"]);
    mail.sender.answers.lock().unwrap().clear();
    hub.clock.advance(MINUTE);
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(
        mail.sender.sent_to(),
        ["olga@example.com", "v1@example.com"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_outbox_takes_no_more_rows_and_says_so_once_an_hour() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    let mut list: Vec<String> = (0..20).map(|i| format!("p{i}@example.com")).collect();
    list.extend(["owner", "collaborators", "viewers"].map(str::to_owned));
    let list: Vec<&str> = list.iter().map(String::as_str).collect();
    let space = script(hub, "nightly", "").await;
    set_lists(hub, space.id, &lists(&list, &[])).await.unwrap();
    let fit = usize::try_from(openseat_store::model::OUTBOX_PER_SPACE).unwrap() / list.len();
    for _ in 0..fit {
        let run = run_once(hub, space.id, RunBehaviour::succeeds(&[])).await;
        assert_eq!(outbox(hub, run.id).await.len(), list.len());
    }
    assert!(hub.events.kinds("mail.rate_limited").is_empty());
    let full = run_once(hub, space.id, RunBehaviour::succeeds(&[])).await;
    assert_eq!(full.state, RunState::Succeeded);
    assert!(outbox(hub, full.id).await.is_empty());
    // The event is written after the run is over: give it a moment.
    let mut event = hub.events.last("mail.rate_limited");
    for _ in 0..2000 {
        if event.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        event = hub.events.last("mail.rate_limited");
    }
    let event = event.expect("the full outbox is reported");
    assert_eq!(event.space_id, Some(space.id));
    assert_eq!(event.detail["run"], full.id.to_string());
    assert_eq!(event.detail["dropped"], list.len());
    // Once per space and hour.
    let again = run_once(hub, space.id, RunBehaviour::succeeds(&[])).await;
    assert!(outbox(hub, again.id).await.is_empty());
    assert_eq!(hub.events.kinds("mail.rate_limited").len(), 1);
}

/// The start of the next clock hour, and a second.
fn to_next_hour(hub: &Hub) {
    let hour = 3_600_000;
    let next = (hub.now() / hour + 1) * hour + 1_000;
    hub.clock.advance(Duration::from_millis(
        u64::try_from(next - hub.now()).unwrap(),
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_s_limit_neither_stops_nor_counts_the_owner_s_failure_mail() {
    let mail = with_mail(200, 1).await;
    let hub = &mail.hub;
    to_next_hour(hub);
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.recipients
        .set(MailRole::Viewers, &["v1@example.com", "v2@example.com"]);
    // Failure mail to the owner first: it leaves the Hub's hour alone.
    let (space, _) = mailed_run(&mail, &["viewers"], &["owner"], false).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped), (1, 0));
    // The Hub's hour of one mail is then used up by a success.
    run_once(hub, space.id, RunBehaviour::succeeds(&[])).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped), (1, 1));
    // With the hour full, the owner still hears of a failure at once.
    let failed = run_once(hub, space.id, RunBehaviour::fails(1)).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped, report.postponed), (1, 0, 0));
    assert_eq!(mail.sender.sent_to().last().unwrap(), "olga@example.com");
    assert!(outbox(hub, failed.id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_hears_of_failures_twelve_times_an_hour_at_most() {
    let mail = with_mail(3, 2000).await;
    let hub = &mail.hub;
    to_next_hour(hub);
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    let (space, _) = mailed_run(&mail, &[], &["owner"], false).await;
    hub.deployer.tick_outbox().await.unwrap();
    for _ in 1..13 {
        run_once(hub, space.id, RunBehaviour::fails(1)).await;
        hub.deployer.tick_outbox().await.unwrap();
    }
    let owner_mails = |mail: &Mail| {
        mail.sender
            .sent_to()
            .iter()
            .filter(|a| *a == "olga@example.com")
            .count()
    };
    // Twelve, though the space's limit is three: the owner's failure
    // mail is exempt from it, and bounded on its own.
    assert_eq!(owner_mails(&mail), 12);
    let limited = hub.events.last("mail.rate_limited").unwrap();
    assert_eq!(limited.space_id, Some(space.id));
    assert_eq!(limited.detail["dropped"], 1);
    run_once(hub, space.id, RunBehaviour::fails(1)).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!((report.sent, report.dropped), (0, 1));
    assert_eq!(hub.events.kinds("mail.rate_limited").len(), 1);
    // The next hour, again.
    to_next_hour(hub);
    run_once(hub, space.id, RunBehaviour::fails(1)).await;
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(owner_mails(&mail), 13);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_mail_sent_is_recorded_at_once_so_a_stop_mails_nobody_twice() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(
        MailRole::Viewers,
        &["v1@example.com", "v2@example.com", "v3@example.com"],
    );
    mail.sender
        .answers
        .lock()
        .unwrap()
        .insert("v2@example.com".into(), Answer::Hang);
    let (_, run) = mailed_run(&mail, &["viewers"], &[], true).await;
    // The Hub stops while it sends the second mail: the look is ended
    // once the second mail is under way, however long the first took.
    let look = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.tick_outbox().await })
    };
    hub.until("the second mail to be under way", || async {
        mail.sender.tries() == 2
    })
    .await;
    look.abort();
    assert!(look.await.unwrap_err().is_cancelled());
    assert_eq!(mail.sender.sent_to(), ["v1@example.com"]);
    let rows = outbox(hub, run.id).await;
    assert_eq!(rows[0].done, ["v1@example.com"]);
    assert_eq!(rows[0].attempts, 0);
    // The next look goes on where it stopped.
    mail.sender.answers.lock().unwrap().clear();
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(
        mail.sender.sent_to(),
        ["v1@example.com", "v2@example.com", "v3@example.com"]
    );
    assert!(outbox(hub, run.id).await.is_empty());
}

/// [5.2a2, C116(5)] A mail whose sender is killed between sending and
/// recording arrives once or twice, never zero times. The outbox sends
/// and then records; nothing is marked before the sending. So a mail
/// that was sent and not recorded is sent again by the next look, and
/// no other mail is sent twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mail_whose_sender_is_killed_between_sending_and_recording_arrives_twice_at_most() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(
        MailRole::Viewers,
        &["v1@example.com", "v2@example.com", "v3@example.com"],
    );
    let (_, run) = mailed_run(&mail, &["viewers"], &[], true).await;
    // The first mail is sent; the look is killed before it has recorded
    // it.
    hub.store.hold("mark_mail_done", 1);
    let look = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.tick_outbox().await })
    };
    hub.until("the first mail to be sent and not recorded", || async {
        hub.store.held("mark_mail_done") == 1
    })
    .await;
    look.abort();
    assert!(look.await.unwrap_err().is_cancelled());
    hub.store.let_go("mark_mail_done");
    assert_eq!(mail.sender.sent_to(), ["v1@example.com"]);
    let rows = outbox(hub, run.id).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].done.is_empty(), "nothing was recorded: {rows:?}");
    // The next look, as the next holder of the lease makes it: the mail
    // that was sent and not recorded goes a second time, the others once.
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(
        mail.sender.sent_to(),
        [
            "v1@example.com",
            "v1@example.com",
            "v2@example.com",
            "v3@example.com"
        ]
    );
    assert!(outbox(hub, run.id).await.is_empty());
    // And never a third time.
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.sent_to().len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_stops_within_its_time_even_inside_one_run() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    let viewers: Vec<String> = (1..=5).map(|i| format!("v{i}@example.com")).collect();
    let viewers: Vec<&str> = viewers.iter().map(String::as_str).collect();
    mail.recipients.set(MailRole::Viewers, &viewers);
    let (_, run) = mailed_run(&mail, &["viewers"], &[], true).await;
    // Each mail takes six seconds; a look takes ten at most.
    *mail.sender.slow.lock().unwrap() = Some((hub.clock.clone(), Duration::from_secs(6)));
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(report.sent, 2, "{report:?}");
    let rows = outbox(hub, run.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attempts, 0);
    assert_eq!(rows[0].done.len(), 2);
    hub.deployer.tick_outbox().await.unwrap();
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.sent_to(), viewers);
    assert!(outbox(hub, run.id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_whose_recipients_cannot_be_worked_out_is_given_up_after_a_day() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    *mail.recipients.broken.lock().unwrap() = true;
    let (space, run) = mailed_run(&mail, &[], &["owner"], false).await;
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(report.postponed, 1, "{report:?}");
    assert_eq!(outbox(hub, run.id).await[0].attempts, 1);
    for _ in 0..14 {
        hub.clock.advance(MINUTE * 120);
        hub.deployer.tick_outbox().await.unwrap();
    }
    assert!(outbox(hub, run.id).await.is_empty());
    let event = hub.events.last("mail.send_failed").unwrap();
    assert_eq!(event.space_id, Some(space.id));
    assert_eq!(event.detail["given_up"], 1);
    assert!(mail.sender.sent_to().is_empty());
}

// ----- G-3: which runs are mailed -----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_run_mails_the_owner() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.recipients.set(MailRole::Viewers, &["v1@example.com"]);
    let space = script(hub, "nightly", "").await;
    set_lists(hub, space.id, &lists(&["viewers"], &["owner"]))
        .await
        .unwrap();
    let run = run_once(hub, space.id, RunBehaviour::Lost).await;
    assert_eq!(run.state, RunState::Lost);
    let report = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(report.sent, 1, "{report:?}");
    assert_eq!(mail.sender.sent_to(), ["olga@example.com"]);
    let facts = mail.facts.lock().unwrap().clone();
    assert_eq!(facts[0].result, MailResult::Lost);
    assert_eq!(facts[0].run, run.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_render_of_a_deployment_or_a_rollback_mails_nobody() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    mail.recipients.set(MailRole::Viewers, &["v1@example.com"]);
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n\
                   [retention]\noutputs_kept = 1\n";
    let files = |text| vec![("openseat.toml", project), ("report.qmd", text)];
    // Both lists name everyone, before the first render.
    let everyone = ["owner", "collaborators", "viewers", "finance@example.com"];
    set_lists(hub, space.id, &lists(&everyone, &everyone))
        .await
        .unwrap();
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &files("# One\n")).await;
    let first = hub.active_version(space.id).await;
    for text in ["two", "three"] {
        hub.fake
            .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", text)]));
        hub.deploy(space.id, &files(text)).await;
    }
    // A render that fails fails its deployment, and mails nobody either.
    hub.fake.push_run_behaviour(RunBehaviour::fails(1));
    let begun = hub.begin(space.id, &files("# Bad\n")).await;
    let failed = hub.finish_as_time_passes(begun.id).await;
    assert_eq!(
        hub.deployer
            .run(failed.run_id.unwrap())
            .await
            .unwrap()
            .state,
        RunState::Failed
    );
    // The first version's output is pruned, so a rollback to it renders.
    hub.clock.advance(Duration::from_secs(11 * 60));
    hub.deployer.run_once(hub.now()).await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one again")]));
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            u32::try_from(first.number).unwrap(),
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    let runs = hub.store.list_runs(space.id, None, 10).await.unwrap();
    let triggers: Vec<RunTrigger> = runs.iter().map(|r| r.trigger).collect();
    assert!(triggers.contains(&RunTrigger::Rollback), "{triggers:?}");
    assert!(
        triggers
            .iter()
            .all(|t| matches!(t, RunTrigger::Deploy | RunTrigger::Rollback))
    );
    assert!(hub.store.due_mail(i64::MAX, 100).await.unwrap().is_empty());
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.tries(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_the_space_asked_for_through_its_hub_socket_mails_once() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    let space = script(hub, "nightly", "").await;
    set_lists(hub, space.id, &lists(&["owner"], &["owner"]))
        .await
        .unwrap();
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    // What the Hub socket's request to start a run does.
    let run = hub
        .deployer
        .request_run_by(space.id, Some(hub.user), RunTrigger::SelfAccess)
        .await
        .unwrap();
    let run = ended(hub, run.id).await;
    assert_eq!(run.trigger, RunTrigger::SelfAccess);
    assert_eq!(outbox(hub, run.id).await.len(), 1);
    hub.deployer.tick_outbox().await.unwrap();
    hub.clock.advance(MINUTE);
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.sent_to(), ["olga@example.com"]);
}

fn at(text: &str) -> i64 {
    text.parse::<openseat_types::api::Timestamp>()
        .unwrap()
        .as_millis()
}

/// Lets time pass to `to` without the scheduler looking.
fn pass_to(hub: &Hub, to: i64) {
    hub.clock.advance(Duration::from_millis(
        u64::try_from(to - hub.now()).unwrap(),
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_run_mails_and_a_refused_firing_does_not() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.com"]);
    hub.clock.move_wall(at("2026-12-01T06:59:00Z") - hub.now());
    let space = script(hub, "nightly", "[job]\nschedule = \"0 7 * * *\"\n").await;
    set_lists(hub, space.id, &lists(&["owner"], &["owner"]))
        .await
        .unwrap();
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    pass_to(hub, at("2026-12-01T07:00:01Z"));
    let started = hub.deployer.tick_schedules().await.unwrap().started;
    assert_eq!(started.len(), 1);
    let run = ended(hub, started[0]).await;
    assert_eq!(run.trigger, RunTrigger::Schedule);
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.sent_to(), ["olga@example.com"]);

    // A run that is still going: the next firing is refused, and mails
    // nobody. The run itself is cancelled, which mails nobody either.
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    pass_to(hub, at("2026-12-02T07:00:01Z"));
    let report = hub.deployer.tick_schedules().await.unwrap();
    assert_eq!((report.started.len(), report.refused), (0, 1));
    assert!(hub.events.last("schedule.firing_refused").is_some());
    hub.deployer
        .cancel_run(going.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(ended(hub, going.id).await.state, RunState::Cancelled);
    assert!(hub.store.due_mail(i64::MAX, 100).await.unwrap().is_empty());
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.tries(), 1);
}

// Variants of a document (stage 3d, piece 3d.2-B): each variant's runs
// are mailed by its own settings, or for a variant without them by the
// default's `on_failure` alone; the mail names the variant and links to
// its address, never to its values.

const REPORT: &str = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n\
    [params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n\n\
    [variants.apac]\nparams = { region = \"APAC-SECRET-VALUE\" }\nschedule = \"0 7 * * *\"\n\n\
    [variants.amer]\nparams = { region = \"AMER\" }\n";

async fn report(hub: &Hub) -> Space {
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "default")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", REPORT), ("report.qmd", "# Report\n")],
    )
    .await;
    // The deployment queued a refresh of each variant: they end before
    // the test goes on, so that no run or firing meets one.
    for _ in 0..4000 {
        let refreshing = hub
            .store
            .list_unfinished_runs()
            .await
            .unwrap()
            .into_iter()
            .any(|run| run.space_id == space.id && run.trigger == RunTrigger::Refresh);
        if !refreshing {
            return hub.reload(space.id).await;
        }
        hub.breathe().await;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("the refresh runs did not end");
}

async fn run_variant(hub: &Hub, space: SpaceId, name: &str, behaviour: RunBehaviour) -> Run {
    hub.fake.push_run_behaviour(behaviour);
    let run = hub
        .deployer
        .request_run_with(
            space,
            Some(hub.user),
            &openseat_deploy::RunRequest {
                variant: Some(name.to_owned()),
                ..openseat_deploy::RunRequest::default()
            },
            RunTrigger::Api,
        )
        .await
        .unwrap();
    ended(hub, run.id).await
}

fn page() -> RunBehaviour {
    RunBehaviour::succeeds(&[("index.html", "page")])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_variant_has_mail_settings_of_its_own() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    let space = report(hub).await;
    let set = |variant: &'static str, wanted: SetMailSettings| async move {
        let revision = hub
            .deployer
            .variant_mail_settings(space.id, variant)
            .await?
            .revision;
        hub.deployer
            .set_variant_mail_settings(space.id, variant, hub.user, revision, &wanted)
            .await
    };
    set("", lists(&["viewers"], &["owner"])).await.unwrap();
    let apac = set(
        "apac",
        lists(&["apac-sales@example.test"], &["ops@example.test"]),
    )
    .await
    .unwrap();
    assert_eq!(apac.revision, 1);
    assert_eq!(apac.on_success, ["apac-sales@example.test"]);
    let changed = hub.events.last("space.mail_changed").unwrap();
    assert_eq!(changed.detail["variant"], "apac");
    // The default's are as they were; `amer` has none of its own.
    let default = hub.deployer.mail_settings(space.id).await.unwrap();
    assert_eq!(default.on_success, ["viewers"]);
    let amer = hub
        .deployer
        .variant_mail_settings(space.id, "amer")
        .await
        .unwrap();
    assert!(amer.on_success.is_empty() && amer.on_failure.is_empty());
    assert_eq!(amer.revision, 0);
    // A variant the settings do not have.
    assert_eq!(
        hub.deployer
            .variant_mail_settings(space.id, "emea")
            .await
            .unwrap_err()
            .code,
        ErrorCode::VariantsUnknown
    );
    assert_eq!(
        set("emea", lists(&["owner"], &[])).await.unwrap_err().code,
        ErrorCode::VariantsUnknown
    );
    // The same rules as the default's.
    assert_eq!(
        set("apac", lists(&["x@elsewhere.test"], &[]))
            .await
            .unwrap_err()
            .code,
        ErrorCode::MailRecipientNotAllowed
    );
    // Two empty lists remove them.
    assert_eq!(set("apac", lists(&[], &[])).await.unwrap().revision, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_variants_runs_are_mailed_by_its_own_lists_with_its_name_and_address() {
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["olga@example.test"]);
    mail.recipients
        .set(MailRole::Viewers, &["vera@example.test"]);
    let set_at = hub.now();
    let space = report(hub).await;
    let set = |variant: &'static str, wanted: SetMailSettings| async move {
        hub.deployer
            .set_variant_mail_settings(space.id, variant, hub.user, 0, &wanted)
            .await
            .unwrap()
    };
    set("", lists(&["viewers"], &["owner"])).await;
    set("apac", lists(&["apac-sales@example.test"], &[])).await;

    // A firing of `apac`'s schedule: its run is mailed to `apac`'s list
    // alone, with its name and its address, and no value.
    let firing = set_at - set_at.rem_euclid(86_400_000) + 7 * 3_600_000 + 86_400_000;
    hub.clock.advance(Duration::from_millis(
        u64::try_from(firing + 1000 - hub.now()).unwrap(),
    ));
    hub.fake.push_run_behaviour(page());
    let report = hub.deployer.tick_schedules().await.unwrap();
    assert_eq!(report.started.len(), 1, "{report:?}");
    let run = ended(hub, report.started[0]).await;
    assert_eq!(
        (run.variant.as_str(), run.state),
        ("apac", RunState::Succeeded)
    );
    let rows = outbox(hub, run.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].entry.as_str(), rows[0].variant.as_str()),
        ("apac-sales@example.test", "apac")
    );
    mail.facts.lock().unwrap().clear();
    let sent = hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(sent.sent, 1);
    assert_eq!(mail.sender.sent_to(), ["apac-sales@example.test"]);
    let facts = mail.facts.lock().unwrap().pop().unwrap();
    assert_eq!(facts.variant.as_deref(), Some("apac"));
    assert_eq!(
        facts.url,
        "https://report.apps.example.com/.openseat/variants/apac/"
    );
    assert_eq!(facts.space, "report");
    // What the mail is written from holds no value (C16).
    assert!(!format!("{facts:?}").contains("APAC-SECRET-VALUE"));

    // `apac` has no `on_failure`: its failure mails nobody, not the
    // default's list.
    let failed = run_variant(hub, space.id, "apac", RunBehaviour::fails(1)).await;
    assert_eq!(failed.state, RunState::Failed);
    assert!(outbox(hub, failed.id).await.is_empty());

    // `amer` has no settings of its own: a success mails nobody, the
    // default's `on_success` included...
    let ok = run_variant(hub, space.id, "amer", page()).await;
    assert_eq!(ok.state, RunState::Succeeded);
    assert!(outbox(hub, ok.id).await.is_empty());
    // ...and a failure goes to the default's `on_failure`, naming `amer`.
    let failed = run_variant(hub, space.id, "amer", RunBehaviour::fails(1)).await;
    let rows = outbox(hub, failed.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].entry.as_str(), rows[0].variant.as_str()),
        ("owner", "amer")
    );
    let before = mail.sender.sent_to().len();
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(&mail.sender.sent_to()[before..], ["olga@example.test"]);
    let facts = mail.facts.lock().unwrap().pop().unwrap();
    assert_eq!(facts.variant.as_deref(), Some("amer"));
    assert!(facts.url.ends_with("/.openseat/variants/amer/"));

    // The default's runs keep the default's lists and address.
    hub.fake.push_run_behaviour(page());
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let run = ended(hub, run.id).await;
    let rows = outbox(hub, run.id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].entry.as_str(), rows[0].variant.as_str()),
        ("viewers", "")
    );
    hub.deployer.tick_outbox().await.unwrap();
    let facts = mail.facts.lock().unwrap().pop().unwrap();
    assert_eq!(facts.variant, None);
    assert_eq!(facts.url, "https://report.apps.example.com/");
}

/// [5.2d1b, C129(1)] A Hub that rejoins in its process takes its runs
/// back: the member it was is ended, it joins as a new member, and the
/// runs it carried are moved to that member and carried on. A run that
/// then fails is ended once, with its retry; a run that then succeeds is
/// ended once, with its mail row, its output's record and the
/// publication. Each row names the new member. Before the take-back was
/// built, both runs stayed `running` until the Hub was started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_that_rejoins_in_its_process_ends_the_runs_it_carried() {
    use openseat_store::model::NodeId;
    use openseat_store::repo::MemberRepo;
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    let nightly = script(hub, "nightly", "[job]\nretries = 1\n").await;
    let pages = hub
        .deployer
        .ensure_space(&"pages".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(
        pages.id,
        &[
            (
                "openseat.toml",
                "schema_version = 1\n\n[space]\nname = \"pages\"\ntype = \"quarto\"\n",
            ),
            ("report.qmd", "# One\n"),
        ],
    )
    .await;
    let first = hub
        .store
        .current_output(pages.id, "")
        .await
        .unwrap()
        .unwrap();
    set_lists(hub, pages.id, &lists(&["viewers"], &["owner"]))
        .await
        .unwrap();

    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let failing = hub
        .deployer
        .request_run(nightly.id, Some(hub.user))
        .await
        .unwrap();
    let rendering = hub
        .deployer
        .request_run(pages.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("both runs to be going", || async {
        hub.fake.running_runs().len() == 2
            && hub.backend.looked_at(failing.id)
            && hub.backend.looked_at(rendering.id)
    })
    .await;
    for id in [failing.id, rendering.id] {
        assert_eq!(hub.deployer.run(id).await.unwrap().node_id, "node-1");
    }

    // The member is ended while its process lives, as a command that
    // tries the lease ends a silent member; the Hub joins again, and
    // does what a rejoin does: it is the new member, and takes back
    // what the earlier one ran.
    assert!(
        hub.store
            .leave_member(&NodeId("node-1".to_owned()), true)
            .await
            .unwrap()
    );
    join_member_as(&hub.store.inner, "node-1b", "node-1", true).await;
    hub.deployer.set_member("node-1b");
    let taking = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.take_back_member("node-1").await })
    };
    // The earlier member's tasks stop at their next look.
    hub.until("the runs to be taken back", || async {
        hub.clock.advance(Duration::from_millis(500));
        taking.is_finished()
    })
    .await;
    let back = taking.await.unwrap();
    let mut kept = back.kept.clone();
    kept.sort();
    let mut both = vec![failing.id, rendering.id];
    both.sort();
    assert_eq!(kept, both, "{back:?}");
    assert!(back.stopped.is_empty(), "{back:?}");
    for id in [failing.id, rendering.id] {
        let row = hub.deployer.run(id).await.unwrap();
        assert_eq!(row.state, RunState::Running, "{row:?}");
        assert_eq!(row.node_id, "node-1b", "{row:?}");
        assert!(hub.deployer.run_in_hand(id), "carried by a new task");
    }
    assert_eq!(hub.fake.running_runs().len(), 2, "no unit was stopped");

    // The runs end after the rejoin.
    assert!(hub.fake.set_run_output(
        rendering.id,
        FakeOutput::Files(vec![("index.html".to_owned(), "two".to_owned())])
    ));
    assert!(hub.fake.end_run(rendering.id, RunEnd::Success, Some(0)));
    assert!(hub.fake.end_run(failing.id, RunEnd::Failed, Some(1)));
    let failed = ended(hub, failing.id).await;
    let rendered = ended(hub, rendering.id).await;

    assert_eq!(failed.state, RunState::Failed, "{failed:?}");
    assert_eq!(failed.node_id, "node-1b");
    let retries: Vec<Run> = hub
        .store
        .list_runs(nightly.id, None, 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.retry_of == Some(failing.id))
        .collect();
    assert_eq!(retries.len(), 1, "the retry is stored with the end");
    assert!(outbox(hub, failing.id).await.is_empty());

    assert_eq!(rendered.state, RunState::Succeeded, "{rendered:?}");
    assert_eq!(rendered.node_id, "node-1b");
    let rows = outbox(hub, rendering.id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].entry, "viewers");
    let outputs = hub.store.list_outputs(pages.id).await.unwrap();
    assert_eq!(outputs.len(), 2, "the output is recorded: {outputs:?}");
    let current = hub
        .store
        .current_output(pages.id, "")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(current.id, first.id, "the output is published");
    assert_eq!(current.run_id, rendering.id);

    for id in [failing.id, rendering.id] {
        let ends = hub
            .events
            .all()
            .into_iter()
            .filter(|event| event.kind == "run.failed" || event.kind == "run.succeeded")
            .filter(|event| event.detail["run"] == id.to_string())
            .count();
        assert_eq!(ends, 1, "run {id} is ended once");
    }
}

/// The member a test's janitor works as.
struct JanitorOf(openseat_store::model::NodeId);

impl openseat_deploy::janitor::MemberView for JanitorOf {
    fn id(&self) -> openseat_store::model::NodeId {
        self.0.clone()
    }
    fn beats_on_time(&self, _database_now: i64) -> bool {
        true
    }
    fn can_work(&self) -> bool {
        true
    }
}

/// [5.2d1b, C95, C118(6), C124(5)] What the janitor does with the runs
/// of a member that was declared gone. Before the wait is over on both
/// clocks nothing is lost: not when its own clock alone says so, and
/// not when the database's alone does. After it, a run the member left
/// going is `lost` with `may_still_run`: no retry is stored although
/// the job has retries, and the mail of a failure is queued. A run that
/// was taken back by another member meanwhile is left alone, and so is
/// a run that waits. A waiting run of a deployment of the cleaned
/// member is ended. A further pass changes nothing, and the member's
/// row can be removed although a waiting run still names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_janitor_loses_the_runs_a_gone_member_left_after_both_waits() {
    the_janitor_loses_the_run_a_gone_member_left(false).await;
}

/// The same, for a run that has a moving deadline (C79, C101): the wait is
/// longer than the grace, so the run was stopped by its deadline. It is
/// lost with the detail `deadline` and, as it certainly does not go any
/// more, tried again under the job's `retries`; the retry is stored with
/// the end and there is no mail of a failure for a run that is tried
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_janitor_loses_the_run_of_a_gone_member_that_has_a_deadline_as_one_to_try_again() {
    the_janitor_loses_the_run_a_gone_member_left(true).await;
}

async fn the_janitor_loses_the_run_a_gone_member_left(deadline: bool) {
    use openseat_deploy::janitor::{self, Janitor, MemberView, Times};
    use openseat_store::model::NodeId;
    use openseat_store::repo::MemberRepo;
    use openseat_store::testing_postgres::StoreAt;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let mail = with_mail(200, 2000).await;
    let hub = &mail.hub;
    if matches!(&*hub.host.at, StoreAt::Sqlite(_)) {
        eprintln!(
            "SKIPPED on SQLite (two members that are not ended at once): \
             the_janitor_loses_the_runs_a_gone_member_left_after_both_waits"
        );
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "silent-1", "silent", false).await;
    let gone = NodeId("silent-1".into());
    let me = NodeId("node-1".into());
    // The member that goes silent, on the same host: it starts runs
    // until the test says it has stopped.
    let silent = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            node_id: "silent-1".into(),
            one_member: false,
            ..config()
        },
    );
    let starts = Arc::new(AtomicBool::new(true));
    let gate = Arc::clone(&starts);
    silent
        .deployer
        .gate_starts(Arc::new(move || gate.load(Ordering::SeqCst)));
    silent.deployer.start_runner();

    let mut spaces = Vec::new();
    for name in ["nightly", "weekly", "monthly", "yearly"] {
        let space = hub
            .deployer
            .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
            .await
            .unwrap()
            .0;
        let project = job_project(name, "[job]\nretries = 2\n");
        hub.deploy(
            space.id,
            &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
        )
        .await;
        set_lists(hub, space.id, &lists(&[], &["owner"]))
            .await
            .unwrap();
        spaces.push(space);
    }
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let mut going = Vec::new();
    for space in &spaces[..2] {
        going.push(
            silent
                .deployer
                .request_run(space.id, Some(hub.user))
                .await
                .unwrap(),
        );
    }
    hub.until("both runs to be going", || async {
        hub.fake.running_runs().len() == 2
    })
    .await;
    let (left, taken_back) = (going[0].id, going[1].id);
    if deadline {
        hub.on_the_database(&format!(
            "UPDATE runs SET has_deadline = true WHERE id = '{left}'"
        ))
        .await;
    }
    // The member stops: it starts nothing more and writes no end.
    starts.store(false, Ordering::SeqCst);
    silent.deployer.release_runs();
    let waiting = silent
        .deployer
        .request_run(spaces[2].id, Some(hub.user))
        .await
        .unwrap();
    let stranded = silent
        .deployer
        .request_run(spaces[3].id, Some(hub.user))
        .await
        .unwrap();
    // The last one as the run of a deployment that the member drove.
    hub.on_the_database(&format!(
        "UPDATE runs SET trigger = 'deploy' WHERE id = '{}'",
        stranded.id
    ))
    .await;
    for id in [left, taken_back, waiting.id, stranded.id] {
        assert_eq!(hub.deployer.run(id).await.unwrap().node_id, "silent-1");
    }

    let timeout = Duration::from_millis(1500);
    let times = Times {
        node_timeout: timeout,
        run_grace: Duration::from_secs(120),
    };
    let wait = times.wait();
    let at = Arc::new(AtomicU64::new(10_000_000));
    let read = Arc::clone(&at);
    let own: janitor::OwnClock =
        Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst)));
    let view: Arc<dyn MemberView> = Arc::new(JanitorOf(me.clone()));
    let mut janitor = Janitor::with_clock(&hub.deployer, &view, times, own);

    // Declared and cleaned. The waiting run of its deployment is ended
    // in this pass. A run that is going waits for both clocks.
    tokio::time::sleep(timeout + Duration::from_millis(200)).await;
    store.beat(&me, None).await.unwrap();
    let report = janitor.pass().await;
    assert_eq!(report.declared, vec![gone.clone()], "{report:?}");
    assert_eq!(report.cleaned.len(), 1, "{report:?}");
    assert_eq!(report.stranded, vec![stranded.id], "{report:?}");
    assert!(report.lost.is_empty(), "{report:?}");
    let row = hub.deployer.run(stranded.id).await.unwrap();
    assert_eq!(row.state, RunState::Cancelled, "{row:?}");
    // A further pass changes nothing of that run.
    let report = janitor.pass().await;
    assert!(
        report.lost.is_empty() && report.stranded.is_empty(),
        "{report:?}"
    );

    // The node comes back in time for one run: it is another member's.
    assert!(store.move_run(taken_back, &gone, &me).await.unwrap());

    // The janitor's own clock alone says the wait is over: nothing.
    let mut passed = Duration::ZERO;
    while passed < wait + Duration::from_secs(20) {
        at.fetch_add(10_000, Ordering::SeqCst);
        passed += Duration::from_secs(10);
        let report = janitor.pass().await;
        assert!(report.held && report.lost.is_empty(), "{report:?}");
    }
    assert!(janitor.waits().seen_for(&gone).unwrap() >= wait);
    assert_eq!(
        hub.deployer.run(left).await.unwrap().state,
        RunState::Running
    );

    // The database's clock alone says so, for a holder that counts
    // again: nothing.
    hub.on_the_database(
        "UPDATE nodes SET last_beat_at = last_beat_at - 600000 WHERE id = 'silent-1'",
    )
    .await;
    at.fetch_add(21_000, Ordering::SeqCst);
    let report = janitor.pass().await;
    assert!(report.held && report.lost.is_empty(), "{report:?}");
    assert_eq!(janitor.waits().seen_for(&gone), Some(Duration::ZERO));
    assert_eq!(
        hub.deployer.run(left).await.unwrap().state,
        RunState::Running
    );

    // Both: the run it left going is lost, and that one alone.
    let mut passed = Duration::ZERO;
    let mut lost = Vec::new();
    while passed < wait + Duration::from_secs(20) {
        at.fetch_add(10_000, Ordering::SeqCst);
        passed += Duration::from_secs(10);
        let report = janitor.pass().await;
        assert!(
            passed >= wait || report.lost.is_empty(),
            "lost before the wait: {report:?}"
        );
        lost.extend(report.lost);
    }
    assert_eq!(lost, vec![left]);
    let row = hub.deployer.run(left).await.unwrap();
    assert_eq!(row.state, RunState::Lost, "{row:?}");
    assert_eq!(row.reason, Some(ErrorCode::RunLost));
    assert_eq!(row.node_id, "silent-1");
    assert!(row.finished_at.is_some());
    let event = hub.events.last("run.lost").expect("the event run.lost");
    assert_eq!(event.detail["run"], left.to_string());
    let runs = hub.store.list_runs(spaces[0].id, None, 10).await.unwrap();
    if deadline {
        assert_eq!(event.detail["detail"], "deadline");
        assert_eq!(runs.len(), 2, "the retry is stored: {runs:?}");
        assert!(
            runs.iter().any(|run| run.retry_of == Some(left)),
            "{runs:?}"
        );
        assert!(outbox(hub, left).await.is_empty());
    } else {
        assert_eq!(event.detail["detail"], "may_still_run");
        // Not started again by itself, whatever `retries` says.
        assert_eq!(runs.len(), 1, "no retry is stored: {runs:?}");
        // The mail of a failure is queued with the end.
        let rows = outbox(hub, left).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].entry, "owner");
    }
    // The run that was taken back, and the one that waits.
    let row = hub.deployer.run(taken_back).await.unwrap();
    assert_eq!(row.state, RunState::Running, "{row:?}");
    assert_eq!(row.node_id, "node-1");
    let row = hub.deployer.run(waiting.id).await.unwrap();
    assert_eq!(row.state, RunState::Queued, "{row:?}");
    assert_eq!(row.node_id, "silent-1");
    assert_eq!(hub.fake.running_runs().len(), 2, "no unit was touched");

    // A row whose runs are decided can be removed, although a waiting
    // run still names it: any node starts that one.
    hub.on_the_database("UPDATE nodes SET ended_at = ended_at - 172800000 WHERE id = 'silent-1'")
        .await;
    at.fetch_add(10_000, Ordering::SeqCst);
    let report = janitor.pass().await;
    assert!(
        report.lost.is_empty() && report.stranded.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.removed, 1, "{report:?}");
    assert!(store.member(&gone).await.unwrap().is_none());
}

/// DL-4: the mail of a space of an unknown owner waits for a node of the
/// newer release, which knows who is mailed about it. However much of it
/// waits, the mail of the other spaces is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mail_of_a_space_of_an_unknown_owner_waits_and_holds_no_other_mail_back() {
    let mail = with_mail(1000, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["alice@example.com"]);
    let board = script(hub, "board", "[retention]\nruns_kept = 500\n").await;
    let sales = script(hub, "sales", "").await;
    for space in [&board, &sales] {
        set_lists(hub, space.id, &lists(&[], &["owner"]))
            .await
            .unwrap();
    }
    // More than the sender reads at once, and older than the other.
    let mut waiting = Vec::new();
    for _ in 0..101 {
        waiting.push(run_once(hub, board.id, RunBehaviour::fails(1)).await.id);
    }
    hub.clock.advance(Duration::from_secs(1));
    hub.give_to_an_unknown_owner(board.id).await;
    run_once(hub, sales.id, RunBehaviour::fails(1)).await;

    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.sent_to(), ["alice@example.com"]);
    let said: Vec<String> = mail
        .facts
        .lock()
        .unwrap()
        .iter()
        .map(|f| f.space.to_string())
        .collect();
    assert_eq!(said, ["sales"]);
    for run in [waiting[0], waiting[100]] {
        let rows = outbox(hub, run).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].attempts, 0, "{rows:?}");
    }
}

/// A space whose row cannot be read keeps its own mail waiting, and not
/// that of the other spaces. Its mail is sent once it can be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mail_of_a_space_that_cannot_be_read_holds_no_other_mail_back() {
    let mail = with_mail(1000, 2000).await;
    let hub = &mail.hub;
    mail.recipients.set(MailRole::Owner, &["alice@example.com"]);
    let board = script(hub, "board", "").await;
    let sales = script(hub, "sales", "").await;
    for space in [&board, &sales] {
        set_lists(hub, space.id, &lists(&[], &["owner"]))
            .await
            .unwrap();
        run_once(hub, space.id, RunBehaviour::fails(1)).await;
        hub.clock.advance(Duration::from_secs(1));
    }
    hub.unreadable(board.id).await;
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(mail.sender.sent_to(), ["alice@example.com"]);
    let said = || -> Vec<String> {
        let facts = mail.facts.lock().unwrap();
        facts.iter().map(|f| f.space.to_string()).collect()
    };
    assert_eq!(said(), ["sales"]);
    hub.readable(board.id).await;
    hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(said(), ["sales", "board"]);
}
