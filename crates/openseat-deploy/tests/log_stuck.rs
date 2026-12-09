//! A deployment's log while the data directory does not answer (stage 5,
//! C74, C128): no line of a deployment waits on the directory,
//! and a reader gets an error or nothing within that limit.
//!
//! A program of its own: it replaces the pool of guarded threads of the
//! whole process.

use openseat_deploy::DeployLogs;
use openseat_types::api::deployments::{DeploymentLogEvent, DeploymentState};
use openseat_types::id::DeploymentId;
use openseat_types::paths::Layout;
use openseat_types::shared::{self, Guarded};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The limit of one call in this program.
const LIMIT: Duration = Duration::from_millis(300);

/// The data directory of this program's tests, which run one at a time.
struct Directory {
    /// While set, a call that is held does not return.
    still: AtomicBool,
    /// While set, every call is held; else only the next one.
    all: AtomicBool,
    next: AtomicBool,
}

impl Directory {
    /// Every call stands still from now on.
    fn stand_still(&self) {
        self.all.store(true, Ordering::SeqCst);
        self.still.store(true, Ordering::SeqCst);
    }

    /// The next call stands still, and no other.
    fn hold_the_next_call(&self) {
        self.all.store(false, Ordering::SeqCst);
        self.next.store(true, Ordering::SeqCst);
        self.still.store(true, Ordering::SeqCst);
    }

    fn answer(&self) {
        self.still.store(false, Ordering::SeqCst);
        self.next.store(false, Ordering::SeqCst);
    }
}

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn directory() -> (&'static Directory, tokio::sync::MutexGuard<'static, ()>) {
    static DIRECTORY: OnceLock<Directory> = OnceLock::new();
    let guard = SERIAL.lock().await;
    let mut made = false;
    let directory = DIRECTORY.get_or_init(|| {
        made = true;
        Directory {
            still: AtomicBool::new(false),
            all: AtomicBool::new(true),
            next: AtomicBool::new(false),
        }
    });
    if made {
        let pool = Guarded::new(Some(LIMIT));
        pool.set_before(move || {
            let held = directory.all.load(Ordering::SeqCst)
                || directory.next.swap(false, Ordering::SeqCst);
            while held && directory.still.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        shared::install(pool);
    }
    directory.answer();
    // What the test before left: its calls return, and an answered call
    // says that the directory answers again.
    let pool = shared::pool();
    let began = Instant::now();
    while pool.stuck_threads() > 0 || pool.unanswered_for().is_some() {
        assert!(began.elapsed() < Duration::from_secs(10));
        let _ = pool.call(|| ());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (directory, guard)
}

fn logs() -> (tempfile::TempDir, DeployLogs) {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path(), dir.path().join("run"));
    let logs = DeployLogs::new(&layout);
    (dir, logs)
}

/// The ids of the events in a log's file, and whether the last is the
/// result. Read from the file itself.
fn file_of(logs: &DeployLogs, deployment: DeploymentId) -> (Vec<u64>, bool) {
    let text = std::fs::read_to_string(logs.path(deployment)).unwrap_or_default();
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let ids = records
        .iter()
        .map(|record| record["id"].as_u64().unwrap())
        .collect();
    let result = records
        .last()
        .is_some_and(|record| record["event"] == "result");
    (ids, result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_whose_directory_stands_still_holds_no_line_and_readers_for_one_limit() {
    let (directory, _serial) = directory().await;
    let (_dir, logs) = logs();
    let deployment = DeploymentId::new();
    let log = logs.open(deployment).await.unwrap();
    log.hub("before");
    assert_eq!(logs.read(deployment, 0).len(), 1);
    let mut follower = logs.follow(deployment, 1);

    directory.stand_still();
    let began = Instant::now();
    for n in 0..50 {
        log.hub(&format!("line {n}"));
    }
    let took = began.elapsed();
    assert!(
        took < LIMIT,
        "fifty lines took {took:?}: a line waited on the directory"
    );
    // A reader is answered within the limit of one call, with nothing.
    let began = Instant::now();
    assert!(logs.read(deployment, 0).is_empty());
    assert!(logs.tail(deployment, 3).is_empty());
    assert!(
        logs.read_page(deployment, 0, 1024).await.is_err(),
        "a page that was not read is an error, never the end of the log"
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    directory.answer();
    // The file holds what was written before, and the one write that
    // was in its thread when the directory stood still. The lines given
    // while that write had not returned went to nobody's file.
    let began = Instant::now();
    while logs.read(deployment, 0).is_empty() {
        assert!(began.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (ids, _) = file_of(&logs, deployment);
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
    assert_eq!(ids[0], 1);
    assert!(ids.len() <= 51);
    drop(follower.next());
}

/// [C128(3)] One write of the log is not answered and is given up. The
/// lines that follow are not written while it has not returned, so it
/// cannot land after them. The result is tried all the same: it waits
/// for that write, which returns within the limit of one call here, and
/// is then the last record of the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_after_an_unanswered_write_is_tried_and_is_the_last_record() {
    let (directory, _serial) = directory().await;
    let (_dir, logs) = logs();
    let deployment = DeploymentId::new();
    let log = logs.open(deployment).await.unwrap();
    log.hub("before");
    assert_eq!(logs.read(deployment, 0).len(), 1);

    directory.hold_the_next_call();
    log.hub("held");
    // Given up after the limit; its thread still waits.
    tokio::time::sleep(LIMIT + Duration::from_millis(150)).await;
    log.hub("later");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        file_of(&logs, deployment).0,
        vec![1],
        "nothing is written while a write of this log has not returned"
    );
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        directory.answer();
    });
    assert!(
        log.result(DeploymentState::Succeeded, None).await,
        "the result is tried, not skipped"
    );
    release.await.unwrap();
    let (ids, result) = file_of(&logs, deployment);
    assert_eq!(ids, vec![1, 2, 4], "the write given up, then the result");
    assert!(result);
    assert!(!logs.lacks_result(deployment).await);
    // A second call writes nothing and answers the same.
    assert!(log.result(DeploymentState::Succeeded, None).await);
    assert_eq!(file_of(&logs, deployment).0, vec![1, 2, 4]);
}

/// [C128(3)] The write that was given up does not return in time: the
/// result is not written, and it is not written later either, so the
/// log has no result and the next start writes the end once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_that_cannot_be_begun_is_no_result_and_nothing_lands_after_one() {
    let (directory, _serial) = directory().await;
    let (_dir, logs) = logs();
    let deployment = DeploymentId::new();
    let log = logs.open(deployment).await.unwrap();
    log.hub("before");
    assert_eq!(logs.read(deployment, 0).len(), 1);

    directory.hold_the_next_call();
    log.hub("held");
    tokio::time::sleep(LIMIT + Duration::from_millis(150)).await;
    let began = Instant::now();
    assert!(!log.result(DeploymentState::Succeeded, None).await);
    assert!(began.elapsed() < LIMIT * 3, "{:?}", began.elapsed());
    directory.answer();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (ids, result) = file_of(&logs, deployment);
    assert_eq!(ids, vec![1, 2]);
    assert!(!result);
    assert!(logs.lacks_result(deployment).await);
}

/// [C128(3)] A log whose end the directory does not answer is not a log
/// without a result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_that_the_directory_does_not_answer_is_not_a_log_without_a_result() {
    let (directory, _serial) = directory().await;
    let (_dir, logs) = logs();
    let deployment = DeploymentId::new();
    let log = logs.open(deployment).await.unwrap();
    log.hub("before");
    assert!(logs.lacks_result(deployment).await);
    assert_eq!(
        logs.tail_of(deployment, 1).await.map(|tail| tail.len()),
        Some(1)
    );

    directory.stand_still();
    let began = Instant::now();
    assert!(!logs.lacks_result(deployment).await);
    assert_eq!(logs.tail_of(deployment, 1).await, None);
    assert_eq!(logs.result_of(deployment).await, None);
    assert!(began.elapsed() < Duration::from_secs(3));
    directory.answer();
    assert!(logs.lacks_result(deployment).await);
    assert!(log.result(DeploymentState::Succeeded, None).await);
    assert!(!logs.lacks_result(deployment).await);
    assert!(matches!(
        logs.tail_of(deployment, 1).await.unwrap()[0].event,
        DeploymentLogEvent::Result(_)
    ));
}

/// [C128(4)] No call of the log on the directory holds a thread of the
/// runtime. The runtime here has one thread. While the directory stands
/// still, lines are given, the end of the log is read and the result is
/// asked: a task that sleeps a moment at a time gets its turn all the while.
#[tokio::test]
async fn the_log_waits_for_the_directory_without_a_thread_of_the_runtime() {
    let (directory, _serial) = directory().await;
    let (_dir, logs) = logs();
    let deployment = DeploymentId::new();
    let log = logs.open(deployment).await.unwrap();
    log.hub("before");
    logs.tail_of(deployment, 1).await.unwrap();

    // The longest time between two turns of a task that sleeps ten
    // milliseconds at a time.
    let longest = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&longest);
    let ticker = tokio::spawn(async move {
        let mut last = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let gap = last.elapsed().as_millis() as usize;
            last = Instant::now();
            seen.fetch_max(gap, Ordering::SeqCst);
        }
    });
    directory.stand_still();
    let began = Instant::now();
    longest.store(0, Ordering::SeqCst);
    for n in 0..20 {
        log.line(openseat_types::api::LogStream::Stdout, &format!("line {n}"));
        log.phase(
            openseat_types::api::Phase::Restore,
            openseat_types::api::deployments::PhaseStatus::Started,
            None,
        );
    }
    assert_eq!(logs.tail_of(deployment, 1).await, None);
    assert!(!logs.lacks_result(deployment).await);
    assert!(!log.result(DeploymentState::Failed, None).await);
    let waited = began.elapsed();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let longest = longest.load(Ordering::SeqCst);
    assert!(waited >= LIMIT, "{waited:?}");
    assert!(
        longest < LIMIT.as_millis() as usize * 2 / 3,
        "a task waited {longest} ms for its turn: a thread of the runtime waited on the \
         directory"
    );
    ticker.abort();
    directory.answer();
}
