//! Following a branch (stage 3a): when a followed source is polled, what a
//! new commit deploys, how failures are tried again or given up, and what
//! stops following. The Git service and the check of the source owner are
//! fakes; the clock is the test's.

mod common;

use common::*;
use openseat_deploy::{Deployer, FollowParts, HEAD_DEADLINE, MAX_FETCHES, MAX_TRIES};
use openseat_store::model::{
    Approved, Deployment, DeploymentSource, DeploymentState, Integration, MailKind, Source, Space,
};
use openseat_store::repo::{DeploymentRepo, GroupRepo, IntegrationRepo, MailRepo};
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::integrations::{IntegrationKind, Template};
use openseat_types::api::sources::FollowStop;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{DeploymentId, IntegrationId};
use openseat_types::ports::{
    FetchedBundle, FollowGuard, FollowedSource, PollError, PortFuture, SourcePoller,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(300);

/// What the fake service answers when asked where the ref points.
#[derive(Clone, Debug)]
enum Head {
    At(String),
    Fails(PollError),
    /// No answer, ever.
    Hangs,
}

/// What fetching a commit gives.
#[derive(Clone, Debug)]
enum Commit {
    /// A bundle with these files.
    Files(Vec<(String, String)>),
    /// The fetch fails with this code.
    Fails(ErrorCode),
}

#[derive(Default)]
struct FakeGit {
    head: Mutex<Option<Head>>,
    commits: Mutex<BTreeMap<String, Commit>>,
    heads_asked: Mutex<usize>,
    fetched: Mutex<Vec<String>>,
    deployer: Mutex<Option<Deployer<common::TestStore>>>,
    now: Mutex<i64>,
    /// While set, fetches wait.
    held: AtomicBool,
    released: tokio::sync::Notify,
}

impl FakeGit {
    fn point_at(&self, commit: &str, what: Commit) {
        self.commits.lock().unwrap().insert(commit.to_owned(), what);
        *self.head.lock().unwrap() = Some(Head::At(commit.to_owned()));
    }

    fn fail(&self, error: PollError) {
        *self.head.lock().unwrap() = Some(Head::Fails(error));
    }

    fn heads_asked(&self) -> usize {
        *self.heads_asked.lock().unwrap()
    }

    fn fetched(&self) -> Vec<String> {
        self.fetched.lock().unwrap().clone()
    }

    fn hold_fetches(&self, hold: bool) {
        self.held.store(hold, Ordering::SeqCst);
        if !hold {
            self.released.notify_waiters();
        }
    }

    /// Waits while fetches are held.
    async fn until_released(&self) {
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !self.held.load(Ordering::SeqCst) {
                return;
            }
            released.await;
        }
    }
}

impl SourcePoller for FakeGit {
    fn head<'a>(
        &'a self,
        _source: &'a FollowedSource,
    ) -> PortFuture<'a, std::result::Result<String, PollError>> {
        *self.heads_asked.lock().unwrap() += 1;
        let head = self.head.lock().unwrap().clone();
        Box::pin(async move {
            match head {
                Some(Head::At(commit)) => Ok(commit),
                Some(Head::Fails(error)) => Err(error),
                Some(Head::Hangs) => std::future::pending().await,
                None => Err(PollError::NotFound("no such ref".into())),
            }
        })
    }

    fn fetch<'a>(
        &'a self,
        source: &'a FollowedSource,
        commit: &'a str,
    ) -> PortFuture<'a, Result<FetchedBundle>> {
        self.fetched.lock().unwrap().push(commit.to_owned());
        let what = self.commits.lock().unwrap().get(commit).cloned();
        let deployer = self.deployer.lock().unwrap().clone().unwrap();
        let now = *self.now.lock().unwrap();
        Box::pin(async move {
            self.until_released().await;
            match what {
                Some(Commit::Files(files)) => {
                    let files: Vec<(&str, &str)> = files
                        .iter()
                        .map(|(n, c)| (n.as_str(), c.as_str()))
                        .collect();
                    let stored = deployer
                        .bundles()
                        .store_archive(source.space, &archive(&files), now)
                        .await?;
                    Ok(FetchedBundle {
                        bundle: stored.bundle.id,
                        existing: stored.existing,
                    })
                }
                Some(Commit::Fails(code)) => Err(Error::new(code, "the fetch failed")),
                None => Err(Error::new(ErrorCode::SourceNotFound, "no such commit")),
            }
        })
    }
}

#[derive(Default)]
struct FakeGuard {
    stop: Mutex<Option<FollowStop>>,
    asked: Mutex<usize>,
}

impl FollowGuard for FakeGuard {
    fn owner_can_deploy<'a>(
        &'a self,
        _source: &'a FollowedSource,
        _now: i64,
    ) -> PortFuture<'a, Result<Option<FollowStop>>> {
        *self.asked.lock().unwrap() += 1;
        let stop = *self.stop.lock().unwrap();
        Box::pin(async move { Ok(stop) })
    }
}

struct Following {
    hub: Hub,
    git: Arc<FakeGit>,
    guard: Arc<FakeGuard>,
    space: Space,
    github: Integration,
}

fn integration(now: i64) -> Integration {
    Integration {
        id: IntegrationId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: "github".into(),
        display_name: "GitHub".into(),
        template: Template::Github,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: None,
        client_id: "id".into(),
        client_secret_key_id: "k".into(),
        client_secret_ciphertext: vec![1],
        scopes: vec!["repo".into()],
    }
}

fn good(name: &str, main: &str) -> Commit {
    let project = project(name, "");
    Commit::Files(
        fastapi_files(&project, main)
            .into_iter()
            .map(|(n, c)| (n.to_owned(), c.to_owned()))
            .collect(),
    )
}

/// A bundle whose project file does not parse: its plan fails, the
/// bundle's fault.
fn broken() -> Commit {
    Commit::Files(vec![("openseat.toml".into(), "not a project [".into())])
}

/// A `fastapi` space that follows `main` with the test's user.
async fn following() -> Following {
    following_on(Hub::new().await).await
}

/// [`following`] on this Hub.
async fn following_on(hub: Hub) -> Following {
    let git = Arc::new(FakeGit::default());
    *git.deployer.lock().unwrap() = Some(hub.deployer.clone());
    *git.now.lock().unwrap() = hub.now();
    let guard = Arc::new(FakeGuard::default());
    hub.deployer.set_follow(FollowParts {
        poller: git.clone(),
        guard: guard.clone(),
        interval: INTERVAL,
    });
    let github = integration(hub.now());
    hub.store.insert_integration(&github).await.unwrap();
    let space = follow_new_space(&hub, &github, "sales").await;
    // The first look only learns the source.
    let first = hub.deployer.tick_follow().await.unwrap();
    assert_eq!(first.polled, 0);
    Following {
        hub,
        git,
        guard,
        space,
        github,
    }
}

/// A new space that follows `main` with the test's user.
async fn follow_new_space(hub: &Hub, github: &Integration, name: &str) -> Space {
    let space = hub.space(name).await;
    hub.store
        .put_source(&Source {
            space_id: space.id,
            created_at: hub.now(),
            updated_at: hub.now(),
            revision: 1,
            integration_id: github.id,
            repository: "acme/sales".into(),
            git_ref: "main".into(),
            path: ".".into(),
            set_by: hub.user,
            set_at: hub.now(),
            follow: true,
            tried_commit: None,
            tries: 0,
            tried_given_up: false,
            stopped_reason: None,
            poll_requested_at: None,
            early_polled_at: None,
        })
        .await
        .unwrap();
    space
}

impl Following {
    /// One interval later, one look.
    async fn next_poll(&self) -> openseat_deploy::FollowReport {
        self.hub.clock.advance(INTERVAL);
        *self.git.now.lock().unwrap() = self.hub.now();
        self.look().await
    }

    /// One look without moving the clock, and what the fetches it
    /// started did.
    async fn look(&self) -> openseat_deploy::FollowReport {
        let mut report = self.hub.deployer.tick_follow().await.unwrap();
        let done = self.hub.deployer.follow_work_done().await;
        report.deployed.extend(done.deployed);
        report.stopped.extend(done.stopped);
        report.failed += done.failed;
        report
    }

    async fn source(&self) -> Source {
        self.hub.store.source(self.space.id).await.unwrap().unwrap()
    }

    /// A person's deployment from the source, of `commit`: it does not
    /// stop following.
    async fn begin_from_source(&self, commit: &str, main: &str) -> Deployment {
        let project = project("sales", "");
        let bundle = self
            .hub
            .upload(self.space.id, &fastapi_files(&project, main))
            .await;
        self.hub
            .deployer
            .create_deployment_from(
                self.space.id,
                bundle,
                self.hub.user,
                false,
                Some(DeploymentSource {
                    repository: "acme/sales".into(),
                    git_ref: "main".into(),
                    commit: commit.into(),
                }),
                openseat_deploy::Asked::by_the_hub(),
            )
            .await
            .unwrap()
    }

    /// Records tries of `commit` as following would, without fetching.
    async fn tried(&self, commit: &str, tries: i64) -> Source {
        let mut source = self.source().await;
        for _ in 0..tries {
            source = self
                .hub
                .store
                .try_followed_commit(self.space.id, source.revision, commit, self.hub.now())
                .await
                .unwrap()
                .unwrap();
        }
        source
    }

    async fn deployed(&self, report: &openseat_deploy::FollowReport) -> DeploymentId {
        assert_eq!(report.deployed.len(), 1, "{report:?}");
        let id = report.deployed[0];
        self.hub.finish(id).await;
        id
    }
}

const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const COMMIT_C: &str = "cccccccccccccccccccccccccccccccccccccccc";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_commit_is_deployed_once_as_the_source_owner() {
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    // Polled at most once an interval: a look in between asks nothing.
    let report = f.next_poll().await;
    assert_eq!(report.polled, 1);
    let id = f.deployed(&report).await;
    let row = f.hub.deployment(id).await;
    assert_eq!(row.state, DeploymentState::Succeeded);
    assert_eq!(row.trigger, DeploymentTrigger::Follow);
    assert_eq!(row.user_id, f.hub.user);
    assert_eq!(row.source.as_ref().unwrap().commit, COMMIT_A);
    assert_eq!(f.look().await.polled, 0);
    let source = f.source().await;
    assert_eq!(source.tried_commit.as_deref(), Some(COMMIT_A));
    assert_eq!(source.tries, 1);
    // The space's owner set up following, yet the push is not theirs: no
    // approval is recorded (C14).
    assert_eq!(
        f.hub.store.space_hub(f.space.id).await.unwrap().approved,
        Approved::default()
    );

    // The same commit is not deployed again.
    let again = f.next_poll().await;
    assert_eq!(again.polled, 1);
    assert!(again.deployed.is_empty());
    assert_eq!(f.git.fetched(), [COMMIT_A]);

    // A push is.
    f.git
        .point_at(COMMIT_B, good("sales", &format!("{MAIN_PY}\n# b\n")));
    let pushed = f.next_poll().await;
    f.deployed(&pushed).await;
    let version = f.hub.active_version(f.space.id).await;
    assert_eq!(version.number, 2);
    assert_eq!(f.git.fetched(), [COMMIT_A, COMMIT_B]);
    // Nothing failed or stopped.
    assert!(f.hub.events.kinds("source.follow").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_who_may_no_longer_deploy_stops_following_before_any_request() {
    for reason in [
        FollowStop::OwnerLostAccess,
        FollowStop::ConnectionMissing,
        FollowStop::OwnerInactive,
    ] {
        let f = following().await;
        f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
        *f.guard.stop.lock().unwrap() = Some(reason);
        let report = f.next_poll().await;
        assert_eq!(report.stopped, [(f.space.id, reason)]);
        assert_eq!(f.git.heads_asked(), 0);
        let source = f.source().await;
        assert!(!source.follow);
        assert_eq!(source.stopped_reason, Some(reason));
        let event = f.hub.events.last("source.follow_stopped").unwrap();
        assert_eq!(event.detail["reason"], reason.as_str());
        // Nothing is polled after.
        *f.guard.stop.lock().unwrap() = None;
        assert_eq!(f.next_poll().await.polled, 0);
        assert_eq!(f.git.heads_asked(), 0);
        assert!(f.hub.reload(f.space.id).await.active_version_id.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_the_service_no_longer_takes_stops_following() {
    let f = following().await;
    f.git.fail(PollError::ConnectionMissing);
    let report = f.next_poll().await;
    assert_eq!(
        report.stopped,
        [(f.space.id, FollowStop::ConnectionMissing)]
    );
    assert!(!f.source().await.follow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_that_cannot_be_built_is_given_up_after_one_try_and_mailed() {
    let f = following().await;
    let mail_sent = with_fake_mail(&f.hub);
    f.git.point_at(COMMIT_A, broken());
    let report = f.next_poll().await;
    let id = f.deployed(&report).await;
    let row = f.hub.deployment(id).await;
    assert_eq!(row.state, DeploymentState::Failed);
    let source = f.source().await;
    assert!(source.tried_given_up);
    assert!(source.follow);
    let event = f.hub.events.last("source.follow_failed").unwrap();
    assert_eq!(event.detail["commit"], COMMIT_A);
    assert_eq!(event.detail["tried_again"], false);
    let rows = f.hub.store.due_mail(f.hub.now(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, MailKind::FollowFailed);
    assert_eq!(rows[0].entry, f.hub.user.to_string());
    assert_eq!(rows[0].commit.as_deref(), Some(COMMIT_A));
    assert_eq!(rows[0].deployment_id, Some(id));
    f.hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(*mail_sent.lock().unwrap(), [COMMIT_A.to_owned()]);

    // Not tried again.
    let later = f.next_poll().await;
    assert_eq!(later.polled, 1);
    assert!(later.deployed.is_empty());
    assert_eq!(f.git.fetched(), [COMMIT_A]);

    // The next push is.
    f.git.point_at(COMMIT_B, good("sales", MAIN_PY));
    let pushed = f.next_poll().await;
    let id = f.deployed(&pushed).await;
    assert_eq!(f.hub.deployment(id).await.state, DeploymentState::Succeeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_that_fails_for_now_is_tried_three_times_in_all() {
    let f = following().await;
    f.git
        .point_at(COMMIT_A, Commit::Fails(ErrorCode::SourceUnavailable));
    for tries in 1..=3 {
        let report = f.next_poll().await;
        assert_eq!(report.failed, 1, "try {tries}");
        assert_eq!(f.source().await.tries, tries);
    }
    assert!(f.source().await.tried_given_up);
    let report = f.next_poll().await;
    assert_eq!(report.failed, 0);
    assert_eq!(f.git.fetched().len(), 3);
    let failed = f.hub.events.kinds("source.follow_failed");
    assert_eq!(failed.len(), 3);
    assert!(
        f.hub
            .store
            .list_deployments(f.space.id, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_second_deployment_starts_while_one_is_in_progress() {
    let f = following().await;
    f.hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let mine = f
        .hub
        .begin(f.space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    f.hub
        .until("the build to begin", || async {
            f.hub.backend.prepares_begun() > 0
        })
        .await;
    f.git
        .point_at(COMMIT_A, good("sales", &format!("{MAIN_PY}\n# a\n")));
    let report = f.next_poll().await;
    assert!(report.deployed.is_empty());
    assert_eq!(f.git.heads_asked(), 0);
    f.hub.backend.hold_prepare(false);
    f.hub.finish(mine.id).await;
    // The upload stopped following: a person's deliberate state wins.
    assert_eq!(
        f.source().await.stopped_reason,
        Some(FollowStop::Superseded)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_holds_the_connection_back_for_as_long_as_asked() {
    let f = following().await;
    f.git.fail(PollError::Refused {
        wait_ms: Some(600_000),
        message: "slow down".into(),
    });
    assert_eq!(f.next_poll().await.polled, 1);
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    // 300 s later: still waiting.
    assert_eq!(f.next_poll().await.polled, 0);
    // 600 s after the refusal: asked again.
    let asked = f.next_poll().await;
    assert_eq!(asked.polled, 1);
    f.deployed(&asked).await;

    // Without a time, an hour.
    f.git.fail(PollError::Refused {
        wait_ms: None,
        message: "forbidden".into(),
    });
    assert_eq!(f.next_poll().await.polled, 1);
    let mut asked = 0;
    for _ in 0..12 {
        asked += f.next_poll().await.polled;
    }
    assert_eq!(asked, 1, "only the poll an hour later");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_does_not_answer_for_an_hour_is_recorded_once() {
    let f = following().await;
    f.git.fail(PollError::NotFound("no ref".into()));
    for _ in 0..30 {
        assert_eq!(f.next_poll().await.polled, 1);
    }
    assert_eq!(f.hub.events.kinds("source.unreachable").len(), 1);
    assert!(f.source().await.follow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_stops_following_and_the_next_push_does_not_undo_it() {
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.deployed(&f.next_poll().await).await;
    f.git
        .point_at(COMMIT_B, good("sales", &format!("{MAIN_PY}\n# b\n")));
    f.deployed(&f.next_poll().await).await;
    assert_eq!(f.hub.active_version(f.space.id).await.number, 2);

    // A rollback that is refused leaves following on.
    assert!(
        f.hub
            .deployer
            .activate_version(
                f.space.id,
                f.hub.user,
                9,
                false,
                openseat_deploy::Asked::by_the_hub()
            )
            .await
            .is_err()
    );
    assert!(f.source().await.follow);

    let change = f
        .hub
        .deployer
        .activate_version(
            f.space.id,
            f.hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    f.hub.succeeded(&change).await;
    let source = f.source().await;
    assert!(!source.follow);
    assert_eq!(source.stopped_reason, Some(FollowStop::Superseded));

    f.git
        .point_at(COMMIT_C, good("sales", &format!("{MAIN_PY}\n# c\n")));
    let report = f.next_poll().await;
    assert_eq!(report.polled, 0);
    assert_eq!(f.hub.active_version(f.space.id).await.number, 1);
}

/// Converts an archive to a `fastapi` bundle of all its files.
struct AsItIs;

impl openseat_types::foreign::ForeignConverter for AsItIs {
    fn format(&self) -> &str {
        "test"
    }

    fn describe(
        &self,
        files: &[openseat_types::ports::FileEntry],
        _read: openseat_types::foreign::ReadFile<'_>,
    ) -> std::result::Result<openseat_types::foreign::Conversion, openseat_types::foreign::Refusal>
    {
        Ok(openseat_types::foreign::Conversion {
            content_type: "fastapi".into(),
            type_settings: BTreeMap::new(),
            interpreter: None,
            add_files: Vec::new(),
            keep_files: files.iter().map(|f| f.path.clone()).collect(),
            lock: openseat_types::foreign::Lock::InBundle("uv.lock".into()),
            notes: Vec::new(),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_of_a_foreign_bundle_stops_following_and_says_so_first() {
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.deployed(&f.next_poll().await).await;
    assert!(f.source().await.follow);

    f.hub.deployer.add_converter(Arc::new(AsItIs));
    let held = f
        .hub
        .deployer
        .hold_archive(
            f.space.id,
            "test",
            &archive(&[("main.py", MAIN_PY), ("uv.lock", UV_LOCK)]),
            f.hub.user,
        )
        .await
        .unwrap();
    let begun = f
        .hub
        .deployer
        .create_deployment_of(
            f.space.id,
            openseat_deploy::deployment::DeployFrom::Foreign(held.id),
            f.hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let ended = f.hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    let source = f.source().await;
    assert!(!source.follow);
    assert_eq!(source.stopped_reason, Some(FollowStop::Superseded));
    // The notice is the first line of the log, which a client shows.
    let lines = f.hub.log_lines(begun.id);
    assert!(
        lines[0].contains("no longer follows its Git source"),
        "{lines:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_during_a_followed_deployment_wins() {
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.deployed(&f.next_poll().await).await;

    f.hub.backend.hold_prepare(true);
    let before = f.hub.backend.prepares_begun();
    f.git
        .point_at(COMMIT_B, good("sales", &format!("{MAIN_PY}\n# b\n")));
    let report = f.next_poll().await;
    let id = report.deployed[0];
    f.hub
        .until("the build to begin", || async {
            f.hub.backend.prepares_begun() > before
        })
        .await;
    let change = f
        .hub
        .deployer
        .activate_version(
            f.space.id,
            f.hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    f.hub.succeeded(&change).await;
    f.hub.backend.hold_prepare(false);
    let ended = f.hub.finish(id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    assert_eq!(f.hub.active_version(f.space.id).await.number, 1);
    // Given up, without a mail.
    assert!(f.source().await.tried_given_up);
    assert!(
        f.hub
            .store
            .due_mail(f.hub.now(), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_following_off_ends_the_polls() {
    let f = following().await;
    assert!(
        f.hub
            .deployer
            .unfollow(f.space.id, f.hub.user)
            .await
            .unwrap()
    );
    assert!(
        !f.hub
            .deployer
            .unfollow(f.space.id, f.hub.user)
            .await
            .unwrap()
    );
    assert_eq!(
        f.source().await.stopped_reason,
        Some(FollowStop::Unfollowed)
    );
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    assert_eq!(f.next_poll().await.polled, 0);
    assert_eq!(f.git.heads_asked(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_pushed_while_a_deployment_is_in_progress_is_deployed_after_it() {
    let f = following().await;
    // A person deploys from the source: following goes on.
    f.hub.backend.hold_prepare(true);
    let mine = f.begin_from_source(COMMIT_A, MAIN_PY).await;
    f.hub
        .until("the build to begin", || async {
            f.hub.backend.prepares_begun() > 0
        })
        .await;
    f.git
        .point_at(COMMIT_B, good("sales", &format!("{MAIN_PY}\n# b\n")));
    let report = f.next_poll().await;
    assert!(report.deployed.is_empty());
    assert_eq!(f.git.heads_asked(), 0);
    f.hub.backend.hold_prepare(false);
    assert_eq!(
        f.hub.finish(mine.id).await.state,
        DeploymentState::Succeeded
    );
    assert!(f.source().await.follow);

    // The next poll deploys the commit pushed meanwhile.
    let id = f.deployed(&f.next_poll().await).await;
    let row = f.hub.deployment(id).await;
    assert_eq!(row.state, DeploymentState::Succeeded);
    assert_eq!(row.source.unwrap().commit, COMMIT_B);
    assert_eq!(f.hub.active_version(f.space.id).await.number, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_who_may_no_longer_deploy_when_the_build_ends_changes_nothing() {
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.deployed(&f.next_poll().await).await;

    f.hub.backend.hold_prepare(true);
    let before = f.hub.backend.prepares_begun();
    f.git
        .point_at(COMMIT_B, good("sales", &format!("{MAIN_PY}\n# b\n")));
    let report = f.next_poll().await;
    let id = report.deployed[0];
    f.hub
        .until("the build to begin", || async {
            f.hub.backend.prepares_begun() > before
        })
        .await;
    // Removed from the space, or disabled, during the build.
    *f.guard.stop.lock().unwrap() = Some(FollowStop::OwnerLostAccess);
    f.hub.backend.hold_prepare(false);
    let ended = f.hub.finish(id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    assert_eq!(f.hub.active_version(f.space.id).await.number, 1);
    let source = f.source().await;
    assert!(!source.follow);
    assert_eq!(source.stopped_reason, Some(FollowStop::OwnerLostAccess));
    let event = f.hub.events.last("source.follow_stopped").unwrap();
    assert_eq!(event.detail["reason"], "owner_lost_access");
    assert_eq!(event.actor_id, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_fetch_holds_back_no_other_space() {
    let f = following().await;
    let mut spaces = vec![f.space.clone()];
    for name in ["north", "south", "east", "west"] {
        spaces.push(follow_new_space(&f.hub, &f.github, name).await);
    }
    // The new sources are learnt.
    f.hub.deployer.tick_follow().await.unwrap();
    f.git.hold_fetches(true);
    // A download that fails in the end, so that no deployment needs a
    // bundle made for its own space.
    f.git
        .point_at(COMMIT_A, Commit::Fails(ErrorCode::SourceUnavailable));
    f.hub.clock.advance(INTERVAL);
    // The look ends while the fetches wait: as many fetches start as the
    // Hub allows at once, and the space left out is not even asked for.
    let asked = f.git.heads_asked();
    let report = f.hub.deployer.tick_follow().await.unwrap();
    assert_eq!(report.polled, MAX_FETCHES);
    assert_eq!(report.fetching, MAX_FETCHES);
    f.hub
        .until("the fetches to start", || async {
            f.git.fetched().len() == MAX_FETCHES
        })
        .await;
    // It waits for the next look with room, not an interval; while there
    // is none, no look asks the Git service about it.
    let again = f.hub.deployer.tick_follow().await.unwrap();
    assert_eq!(again.polled, 0);
    assert_eq!(again.fetching, 0);
    assert_eq!(f.git.heads_asked(), asked + MAX_FETCHES);

    f.git.hold_fetches(false);
    let done = f.hub.deployer.follow_work_done().await;
    assert_eq!(done.failed, MAX_FETCHES);
    let last = f.look().await;
    assert_eq!(last.fetching, 1);
    assert_eq!(last.failed, 1);
    assert_eq!(f.git.fetched().len(), spaces.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_does_not_answer_holds_a_look_back_for_a_while_only() {
    let f = following().await;
    *f.git.head.lock().unwrap() = Some(Head::Hangs);
    f.hub.clock.advance(INTERVAL);
    let deployer = f.hub.deployer.clone();
    let look = tokio::spawn(async move { deployer.tick_follow().await.unwrap() });
    f.hub
        .until("the ref to be asked for", || async {
            f.git.heads_asked() == 1
        })
        .await;
    for _ in 0..1000 {
        if look.is_finished() {
            break;
        }
        f.hub.clock.advance(HEAD_DEADLINE);
        f.hub.breathe().await;
    }
    let report = look.await.unwrap();
    assert_eq!(report.polled, 1);
    assert!(report.deployed.is_empty());
    assert!(f.source().await.follow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_that_made_no_deployment_does_not_count() {
    let f = following().await;
    f.git.hold_fetches(true);
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.hub.clock.advance(INTERVAL);
    let report = f.hub.deployer.tick_follow().await.unwrap();
    assert_eq!(report.fetching, 1);
    assert_eq!(f.source().await.tries, 1);
    // A person deploys the same commit from the source during the fetch.
    f.hub.backend.hold_prepare(true);
    let mine = f.begin_from_source(COMMIT_A, MAIN_PY).await;
    assert_eq!(f.source().await.tries, 2);
    f.git.hold_fetches(false);
    let done = f.hub.deployer.follow_work_done().await;
    assert!(done.deployed.is_empty());
    assert_eq!(done.failed, 0);
    // Only the person's try counts.
    let source = f.source().await;
    assert_eq!(source.tried_commit.as_deref(), Some(COMMIT_A));
    assert_eq!(source.tries, 1);
    assert!(!source.tried_given_up);
    f.hub.backend.hold_prepare(false);
    assert_eq!(
        f.hub.finish(mine.id).await.state,
        DeploymentState::Succeeded
    );
    assert!(f.hub.events.kinds("source.follow_failed").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tries_used_up_by_a_hub_that_stopped_are_given_up_and_mailed() {
    // The Hub stopped during the fetch of the third try.
    let f = following().await;
    let mail_sent = with_fake_mail(&f.hub);
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.tried(COMMIT_A, MAX_TRIES).await;
    let report = f.next_poll().await;
    assert!(report.deployed.is_empty());
    assert!(f.git.fetched().is_empty());
    let source = f.source().await;
    assert!(source.tried_given_up);
    let event = f.hub.events.last("source.follow_failed").unwrap();
    assert_eq!(event.detail["commit"], COMMIT_A);
    assert_eq!(event.detail["tried_again"], false);
    assert_eq!(event.reason, Some(ErrorCode::DeployInterrupted));
    f.hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(*mail_sent.lock().unwrap(), [COMMIT_A.to_owned()]);
    // Not tried again.
    assert!(f.next_poll().await.deployed.is_empty());
    assert!(f.git.fetched().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_deployment_cut_off_by_a_restart_counts_as_a_failed_try() {
    let f = following().await;
    let mail_sent = with_fake_mail(&f.hub);
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    // Its third try, left unfinished by a Hub that stopped.
    f.tried(COMMIT_A, MAX_TRIES).await;
    let project = project("sales", "");
    let bundle = f
        .hub
        .upload(f.space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let now = f.hub.now();
    let row = Deployment {
        id: DeploymentId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        space_id: f.space.id,
        bundle_id: Some(bundle),
        foreign_bundle_id: None,
        keep_settings: false,
        user_id: f.hub.user,
        state: DeploymentState::Restoring,
        error_code: None,
        fault: None,
        version_id: None,
        finished_at: None,
        node_id: f.hub.deployer.config().node_id.clone(),
        run_id: None,
        source: Some(DeploymentSource {
            repository: "acme/sales".into(),
            git_ref: "main".into(),
            commit: COMMIT_A.into(),
        }),
        trigger: DeploymentTrigger::Follow,
    };
    f.hub.store.lock_space(&row).await.unwrap();
    let recovered = f.hub.deployer.recover().await.unwrap();
    assert_eq!(recovered.deployments, [row.id]);
    let failed = f.hub.events.last("source.follow_failed").unwrap();
    assert_eq!(failed.detail["commit"], COMMIT_A);
    assert_eq!(failed.detail["deployment"], row.id.to_string());
    assert_eq!(failed.detail["tried_again"], false);
    assert!(f.source().await.tried_given_up);
    f.hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(*mail_sent.lock().unwrap(), [COMMIT_A.to_owned()]);
    assert!(f.next_poll().await.deployed.is_empty());
    assert!(f.git.fetched().is_empty());
}

/// [C130(3)] The failed try of a followed commit is part of what the
/// stored event of the end marks as done. Two writers end one
/// deployment at once, as a start of its node and the janitor of
/// another node do without a shared data directory: both found no event
/// stored. The store takes the event of one of them, and that one
/// records the failed try. This writer, whose event the store did not
/// take, records none: the commit has one failed try for one
/// deployment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_failed_try_of_an_end_is_recorded_by_the_writer_whose_event_the_store_took() {
    use openseat_store::repo::EventRepo;
    use openseat_types::event::Event;
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.tried(COMMIT_A, 1).await;
    let project = project("sales", "");
    let bundle = f
        .hub
        .upload(f.space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let now = f.hub.now();
    let row = Deployment {
        id: DeploymentId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        space_id: f.space.id,
        bundle_id: Some(bundle),
        foreign_bundle_id: None,
        keep_settings: false,
        user_id: f.hub.user,
        state: DeploymentState::Restoring,
        error_code: None,
        fault: None,
        version_id: None,
        finished_at: None,
        node_id: f.hub.deployer.config().node_id.clone(),
        run_id: None,
        source: Some(DeploymentSource {
            repository: "acme/sales".into(),
            git_ref: "main".into(),
            commit: COMMIT_A.into(),
        }),
        trigger: DeploymentTrigger::Follow,
    };
    f.hub.store.lock_space(&row).await.unwrap();
    let before = f.hub.events.kinds("source.follow_failed").len();
    // This writer is held as it stores its event.
    f.hub.store.hold("insert_end_event", 1);
    let recovering = {
        let deployer = f.hub.deployer.clone();
        tokio::spawn(async move { deployer.recover().await.unwrap() })
    };
    f.hub
        .until("the end's event to be stored", || async {
            f.hub.store.held("insert_end_event") == 1
        })
        .await;
    // The other writer stores its event first.
    let other = Event::new("deployment.failed", now)
        .detail(serde_json::json!({ "deployment": row.id.to_string() }));
    assert!(
        f.hub
            .store
            .inner
            .insert_end_event(row.id, &other)
            .await
            .unwrap()
    );
    f.hub.store.let_go("insert_end_event");
    assert_eq!(recovering.await.unwrap().deployments, [row.id]);
    assert_eq!(
        f.hub.events.kinds("source.follow_failed").len(),
        before,
        "a second failed try for one deployment"
    );
    assert_eq!(f.hub.events.kinds("deployment.failed").len(), 0);
    assert!(!f.source().await.tried_given_up);
    // The log has its result all the same.
    assert!(f.hub.deployer.logs().result(row.id).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_refuses_for_an_hour_is_recorded_once() {
    let f = following().await;
    f.git.fail(PollError::Refused {
        wait_ms: None,
        message: "forbidden".into(),
    });
    // Refused, then asked again only an hour later, and refused again.
    let mut asked = 0;
    for _ in 0..13 {
        asked += f.next_poll().await.polled;
    }
    assert_eq!(asked, 2);
    assert_eq!(f.hub.events.kinds("source.unreachable").len(), 1);
    assert!(f.source().await.follow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_follow_mail_has_its_own_bound_apart_from_every_other_limit() {
    use openseat_store::model::MailCount;
    let f = following().await;
    let mail_sent = with_fake_mail(&f.hub);
    f.git.point_at(COMMIT_A, broken());
    f.deployed(&f.next_poll().await).await;
    let hour = f.hub.now() - f.hub.now().rem_euclid(3_600_000);
    let count = |space, hour, count| {
        let store = f.hub.store.clone();
        async move { store.add_mail_count(space, hour, count).await.unwrap() }
    };
    // The Hub's hour is used up, and so are the space's and the owner's
    // failure mails: none of them holds the mail back.
    count(
        None,
        hour,
        MailCount {
            sent: 100,
            ..MailCount::default()
        },
    )
    .await;
    count(
        Some(f.space.id),
        hour,
        MailCount {
            sent: 10,
            exempt: 12,
            ..MailCount::default()
        },
    )
    .await;
    f.hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(*mail_sent.lock().unwrap(), [COMMIT_A.to_owned()]);
    // Counted on its own, not in the Hub's hour.
    let here = f
        .hub
        .store
        .mail_count(Some(f.space.id), hour)
        .await
        .unwrap();
    assert_eq!((here.sent, here.exempt, here.follow), (10, 12, 1));
    assert_eq!(f.hub.store.mail_count(None, hour).await.unwrap().sent, 100);

    // Its own bound reached: the next one is dropped.
    f.git.point_at(COMMIT_B, broken());
    f.deployed(&f.next_poll().await).await;
    let hour = f.hub.now() - f.hub.now().rem_euclid(3_600_000);
    let used = f
        .hub
        .store
        .mail_count(Some(f.space.id), hour)
        .await
        .unwrap();
    count(
        Some(f.space.id),
        hour,
        MailCount {
            follow: openseat_deploy::FOLLOW_FAILURES_PER_HOUR - used.follow,
            ..MailCount::default()
        },
    )
    .await;
    let report = f.hub.deployer.tick_outbox().await.unwrap();
    assert_eq!(report.dropped, 1);
    assert_eq!(*mail_sent.lock().unwrap(), [COMMIT_A.to_owned()]);
}

/// Mail on, with a sender that records the commit of each follow mail
/// and recipients that name the test's user as the owner.
fn with_fake_mail(hub: &Hub) -> Arc<Mutex<Vec<String>>> {
    use openseat_deploy::MailParts;
    use openseat_types::mail::{Address, MailMessage, MailRole, Recipient, SendError};
    use openseat_types::ports::{MailSender, Recipients};

    struct Sender;
    impl MailSender for Sender {
        fn send<'a>(
            &'a self,
            _message: &'a MailMessage,
        ) -> PortFuture<'a, std::result::Result<String, SendError>> {
            Box::pin(async { Ok("250".into()) })
        }
    }
    struct Owner(openseat_types::id::UserId);
    impl Recipients for Owner {
        fn resolve<'a>(
            &'a self,
            _space: openseat_types::id::SpaceId,
            role: MailRole,
        ) -> PortFuture<'a, Result<Vec<Recipient>>> {
            let user = self.0;
            Box::pin(async move {
                Ok(if role == MailRole::Owner {
                    vec![Recipient {
                        user,
                        address: Address::parse("alice@example.com").unwrap(),
                    }]
                } else {
                    Vec::new()
                })
            })
        }
        fn wants_mail<'a>(&'a self, _address: &'a Address) -> PortFuture<'a, Result<bool>> {
            Box::pin(async { Ok(true) })
        }
    }
    let sent = Arc::new(Mutex::new(Vec::new()));
    let seen = sent.clone();
    hub.deployer.set_mail(MailParts {
        sender: Arc::new(Sender),
        recipients: Arc::new(Owner(hub.user)),
        compose: Arc::new(|f| MailMessage {
            to: f.to.clone(),
            subject: String::new(),
            body: String::new(),
        }),
        compose_follow: Arc::new(move |f| {
            seen.lock().unwrap().push(f.commit.clone());
            MailMessage {
                to: f.to.clone(),
                subject: String::new(),
                body: String::new(),
            }
        }),
        hub_host: "hub.example.com".into(),
        allowed_domains: vec!["example.com".into()],
        per_space_per_hour: 10,
        per_hour: 100,
    });
    sent
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_keeps_following_and_a_push_during_it_is_deployed_once_after_it() {
    use openseat_store::model::{ServerRole, User};
    use openseat_store::repo::UserRepo;
    use openseat_types::api::rebuilds::{RebuildRequest, RebuildSpaceState, RebuildState};
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    f.deployed(&f.next_poll().await).await;
    let now = f.hub.now();
    let admin = User {
        id: openseat_types::id::UserId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: "operator".into(),
        email: None,
        role: ServerRole::Admin,
        password_hash: Some("x".into()),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    };
    f.hub.store.insert_user(&admin).await.unwrap();

    // The next poll is due before the rebuild starts: moving the clock
    // while its instance waits to become ready would run out its time.
    f.hub.clock.advance(INTERVAL);
    *f.git.now.lock().unwrap() = f.hub.now();
    // The rebuild's new instance does not become ready until let go.
    f.hub.fake.hold_probes_of("/openapi.json", true);
    let rebuild = f
        .hub
        .deployer
        .start_rebuild(
            admin.id,
            RebuildRequest {
                spaces: vec!["sales".parse().unwrap()],
                ..RebuildRequest::default()
            },
            &|_| true,
            &|_| true,
            &|_| true,
        )
        .await
        .unwrap();
    let rebuilt = || async {
        f.hub
            .deployer
            .rebuild(rebuild.id)
            .await
            .unwrap()
            .unwrap()
            .spaces[0]
            .deployment_id
    };
    f.hub
        .until("the rebuild's deployment to start", || async {
            match rebuilt().await {
                Some(id) => f.hub.deployment(id).await.state == DeploymentState::Starting,
                None => false,
            }
        })
        .await;
    let deployment = rebuilt().await.unwrap();
    f.git
        .point_at(COMMIT_B, good("sales", &format!("{MAIN_PY}\n# b\n")));
    // A push during the rebuild waits for it: the source is not even
    // asked while a deployment is under way.
    let during = f.look().await;
    assert_eq!(during.polled, 0, "{during:?}");
    assert!(during.deployed.is_empty(), "{during:?}");
    f.hub.fake.hold_probes_of("/openapi.json", false);
    assert_eq!(
        f.hub.finish(deployment).await.state,
        DeploymentState::Succeeded
    );
    f.hub
        .until("the rebuild to end", || async {
            f.hub
                .deployer
                .rebuild(rebuild.id)
                .await
                .unwrap()
                .unwrap()
                .state
                == RebuildState::Finished
        })
        .await;
    let ended = f.hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
    assert_eq!(ended.spaces[0].state, RebuildSpaceState::Succeeded);
    // The rebuilt version is the commit that was active, and following
    // goes on (C58).
    let row = f.hub.deployment(deployment).await;
    assert_eq!(row.trigger, DeploymentTrigger::Rebuild);
    assert_eq!(row.source.as_ref().unwrap().commit, COMMIT_A);
    assert_eq!(f.hub.active_version(f.space.id).await.number, 2);
    let source = f.source().await;
    assert!(source.follow);
    assert_eq!(source.stopped_reason, None);
    assert!(f.hub.events.kinds("source.follow").is_empty());

    // The push is deployed by the next poll, once.
    let id = f.deployed(&f.next_poll().await).await;
    assert_eq!(f.hub.deployment(id).await.source.unwrap().commit, COMMIT_B);
    assert_eq!(f.hub.active_version(f.space.id).await.number, 3);
    assert!(f.next_poll().await.deployed.is_empty());
    assert_eq!(f.git.fetched(), [COMMIT_A, COMMIT_B]);
}

/// [4.1-C] A followed deployment is checked against the follower: once
/// the backend's `publishers` no longer admit the user who set the
/// source, the push fails in the plan phase with `backend.not_allowed`,
/// and the space keeps its version on its own backend (C29).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_deployment_is_checked_against_the_follower() {
    let mut config = config();
    config.publishers.insert("b".into(), vec!["team".into()]);
    let (hub, b) = Hub::with_backends_a_and_b_and(config).await;
    hub.group("team", &[hub.user]).await;
    let f = following_on(hub).await;
    let on_b = project("sales", "[backend]\nname = \"b\"\n");
    let files = |main: &str| {
        Commit::Files(
            fastapi_files(&on_b, main)
                .into_iter()
                .map(|(n, c)| (n.to_owned(), c.to_owned()))
                .collect(),
        )
    };
    f.git.point_at(COMMIT_A, files(MAIN_PY));
    let report = f.next_poll().await;
    let id = f.deployed(&report).await;
    assert_eq!(f.hub.deployment(id).await.state, DeploymentState::Succeeded);
    assert_eq!(f.hub.reload(f.space.id).await.backend.as_deref(), Some("b"));
    let version = f.hub.active_version(f.space.id).await;

    let team = f.hub.store.group_by_name("team").await.unwrap().unwrap();
    f.hub
        .store
        .remove_group_member(team.id, f.hub.user)
        .await
        .unwrap();
    f.git.point_at(COMMIT_B, files("# b\n"));
    let pushed = f.next_poll().await;
    let id = f.deployed(&pushed).await;
    let row = f.hub.deployment(id).await;
    assert_eq!(row.state, DeploymentState::Failed);
    assert_eq!(row.error_code, Some(ErrorCode::BackendNotAllowed));
    assert_eq!(f.hub.active_version(f.space.id).await.id, version.id);
    assert!(
        !f.hub
            .fake
            .calls()
            .iter()
            .any(|c| matches!(c, openseat_exec::fake::Call::PrepareSpace { .. }))
    );
    let _ = b;
}

/// A followed push whose project file asks for `public` asks the Hub as an
/// upload does (C50): where the Hub refuses, the space's first deployment
/// fails in the plan phase and the space stays private.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_push_makes_its_space_public_only_where_the_hub_allows_it() {
    let f = following().await;
    f.hub.deployer.set_public_check(Arc::new(|| {
        Err(openseat_types::error::Error::new(
            openseat_types::error::ErrorCode::IsolationProtectionMissing,
            "public spaces are not available here",
        ))
    }));
    let project = project("sales", "[access]\nvisibility = \"public\"\n");
    f.git.point_at(
        COMMIT_A,
        Commit::Files(
            fastapi_files(&project, MAIN_PY)
                .into_iter()
                .map(|(n, c)| (n.to_owned(), c.to_owned()))
                .collect(),
        ),
    );
    let report = f.next_poll().await;
    let id = f.deployed(&report).await;
    let row = f.hub.deployment(id).await;
    assert_eq!(row.state, DeploymentState::Failed);
    assert_eq!(
        f.hub.deployer.deployment_error(&row).map(|e| e.code),
        Some(openseat_types::error::ErrorCode::IsolationProtectionMissing)
    );
    let space = f.hub.reload(f.space.id).await;
    assert_eq!(
        space.visibility,
        openseat_types::project::Visibility::Private
    );
    assert_eq!(space.active_version_id, None);
}

/// DL-4: a space of an unknown owner goes on following. This release asks
/// neither whether its source owner may deploy, which could stop it, nor
/// the Git service, and writes nothing on its source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_of_an_unknown_owner_is_not_polled_and_goes_on_following() {
    let f = following().await;
    f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
    *f.guard.stop.lock().unwrap() = Some(FollowStop::OwnerLostAccess);
    let before = f.source().await;
    f.hub.give_to_an_unknown_owner(f.space.id).await;
    for _ in 0..3 {
        let report = f.next_poll().await;
        assert_eq!(report.polled, 0, "{report:?}");
        assert!(report.stopped.is_empty(), "{report:?}");
    }
    assert_eq!(f.git.heads_asked(), 0);
    assert_eq!(*f.guard.asked.lock().unwrap(), 0, "the guard was asked");
    // Nor does a person turn it off here, and the answer says so.
    let refused = f.hub.deployer.unfollow(f.space.id, f.hub.user).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::NodeSpaceElsewhere);
    assert_eq!(f.source().await, before);

    // The same when it is given away during the look, before the guard
    // is asked and after the Git service answered.
    for stop in [Some(FollowStop::OwnerLostAccess), None] {
        openseat_store::testing_galaxies::write_owners(
            &f.hub.store.inner,
            f.space.id,
            Some(f.hub.user),
            None,
        )
        .await
        .unwrap();
        *f.guard.stop.lock().unwrap() = stop;
        f.hub.store.hold("list_deployments", 1);
        f.hub.clock.advance(INTERVAL);
        let deployer = f.hub.deployer.clone();
        let look = tokio::spawn(async move { deployer.tick_follow().await.unwrap() });
        f.hub
            .until("the look to be held", || async {
                f.hub.store.held("list_deployments") == 1
            })
            .await;
        f.hub.give_to_an_unknown_owner(f.space.id).await;
        f.hub.store.let_go("list_deployments");
        let report = look.await.unwrap();
        assert!(report.stopped.is_empty(), "{stop:?}: {report:?}");
        assert_eq!(report.fetching, 0, "{stop:?}: {report:?}");
        assert_eq!(f.source().await, before, "{stop:?}");
    }
    assert!(f.hub.events.kinds("source.follow").is_empty());
}

/// DL-4: the space is given away while a commit is fetched, and while it is
/// built. No deployment is made of the first, and the try does not count;
/// the second ends as refused. Neither stops following, also when the
/// source owner may no longer deploy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_of_a_space_given_away_is_not_deployed_and_does_not_stop_following() {
    for built in [false, true] {
        let f = following().await;
        f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
        f.git.hold_fetches(!built);
        f.hub.backend.hold_prepare(built);
        f.hub.clock.advance(INTERVAL);
        let report = f.hub.deployer.tick_follow().await.unwrap();
        assert_eq!(report.fetching, 1);
        let deployment = if built {
            let done = f.hub.deployer.follow_work_done().await;
            assert_eq!(done.deployed.len(), 1, "{done:?}");
            f.hub
                .until("the build", || async {
                    f.hub.backend.prepares_begun() == 1
                })
                .await;
            Some(done.deployed[0])
        } else {
            None
        };
        *f.guard.stop.lock().unwrap() = Some(FollowStop::OwnerLostAccess);
        let asked = *f.guard.asked.lock().unwrap();
        f.hub.give_to_an_unknown_owner(f.space.id).await;
        f.git.hold_fetches(false);
        f.hub.backend.hold_prepare(false);
        let done = f.hub.deployer.follow_work_done().await;
        assert!(done.deployed.is_empty(), "{done:?}");
        assert!(done.stopped.is_empty(), "{done:?}");
        if let Some(id) = deployment {
            let ended = f.hub.finish(id).await;
            assert_eq!(ended.state, DeploymentState::Failed);
            assert_eq!(ended.error_code, Some(ErrorCode::NodeSpaceElsewhere));
        }
        let source = f.source().await;
        assert!(source.follow, "{source:?}");
        assert_eq!(source.stopped_reason, None);
        assert!(!source.tried_given_up);
        assert_eq!(source.tries, i64::from(built), "{source:?}");
        assert!(f.hub.events.kinds("source.follow").is_empty());
        assert_eq!(f.hub.starts(), 0);
        assert_eq!(*f.guard.asked.lock().unwrap(), asked, "the guard was asked");
    }
}

/// The space moves while a commit is fetched: no deployment is made of it
/// for the new owner, the try does not count, and the next look asks the
/// guard, which stops following or lets the commit through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_fetched_under_the_former_owner_is_not_deployed() {
    for stays in [true, false] {
        let f = following().await;
        let gown = f.hub.user("gown").await;
        let analytics = f.hub.galaxy("analytics", gown).await;
        f.git.point_at(COMMIT_A, good("sales", MAIN_PY));
        f.git.hold_fetches(true);
        f.hub.clock.advance(INTERVAL);
        let report = f.hub.deployer.tick_follow().await.unwrap();
        assert_eq!(report.fetching, 1);
        let into = openseat_store::model::MoveTo::Galaxy(analytics);
        let moved = f.hub.move_space(f.space.id, into, f.hub.user).await;
        moved.unwrap();
        f.git.hold_fetches(false);
        let done = f.hub.deployer.follow_work_done().await;
        assert!(done.deployed.is_empty(), "{done:?}");
        assert_eq!(done.failed, 0, "{done:?}");
        let source = f.source().await;
        assert!(source.follow && !source.tried_given_up, "{source:?}");
        assert_eq!(source.tries, 0, "{source:?}");
        assert!(f.hub.events.kinds("source.follow_failed").is_empty());
        if !stays {
            *f.guard.stop.lock().unwrap() = Some(FollowStop::OwnerLostAccess);
        }
        let next = f.next_poll().await;
        if stays {
            f.deployed(&next).await;
        } else {
            assert_eq!(next.stopped.len(), 1, "{next:?}");
            assert!(next.deployed.is_empty(), "{next:?}");
        }
    }
}
