//! The environments' directory when the data directory stands still
//! (stage 5, C132(2), C135(6)): what puts environments right at a start
//! does not read the directory from the caller's task. The pool of this
//! process is one whose calls stand still while the test says so, and
//! no other test of this program uses the directory.

use openseat_exec::backend::{EnvKind, Interpreter};
use openseat_exec::env::{
    BuildSettings, EnvBuilder, EnvRecord, LocalRunner, Platform, RECORD_FILE,
};
use openseat_types::paths::Layout;
use openseat_types::shared::{self, Guarded};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_millis(300);

static STILL: AtomicBool = AtomicBool::new(false);

/// The pool of guarded calls is the process's: the tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn stand_still_while_asked() {
    let pool = Guarded::new(Some(LIMIT));
    pool.set_before(|| {
        while STILL.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    shared::install(pool);
}

/// [C132(2), C135(6)] The listing of the environments to put right is one
/// guarded call. A directory that stands still makes it fail within the
/// limit, and the failure is named for the directory (`envs`), not for a key
/// that the listing found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_listing_of_environments_to_put_right_does_not_wait_on_a_directory_that_stands_still() {
    let _turn = TURN.lock().await;
    stand_still_while_asked();
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path(), dir.path().join("run"));
    let builder = EnvBuilder::new(layout.clone(), BuildSettings::default());
    // A key with a note of a build: a listing that is read finds it.
    let key = "a".repeat(64);
    let envs = dir.path().join("envs");
    std::fs::create_dir_all(&envs).unwrap();
    std::fs::write(envs.join(format!(".building-{key}")), b"").unwrap();

    STILL.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let failed = builder.heal_all(&LocalRunner).await;
    let waited = began.elapsed();
    STILL.store(false, Ordering::SeqCst);

    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "envs", "{failed:?}");
    assert!(waited < LIMIT * 10, "{waited:?}");
    assert!(
        waited >= LIMIT,
        "the call did not wait for its limit: {waited:?}"
    );
}

static CALLS: AtomicUsize = AtomicUsize::new(0);
static STICK_AT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// A pool whose call number `STICK_AT` stands still for three limits.
fn stand_still_at_one_call() {
    let pool = Guarded::new(Some(LIMIT));
    pool.set_before(|| {
        if CALLS.fetch_add(1, Ordering::SeqCst) == STICK_AT.load(Ordering::SeqCst) {
            std::thread::sleep(LIMIT * 3);
        }
    });
    shared::install(pool);
}

/// [C132(2), C135(6)] The rename that sets an environment aside to remove
/// it is one guarded call. Each call that `remove` makes on the directory
/// is made to stand still in turn; for one of them the answer is that the
/// environment could not be moved aside, and the environment is still
/// there. A rename made on the caller's task would never fail so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rename_that_sets_an_environment_aside_is_a_call_that_can_stand_still() {
    let _turn = TURN.lock().await;
    let key = "b".repeat(64);
    let mut messages = Vec::new();
    let mut kept = false;
    for at in 0..40 {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), dir.path().join("run"));
        let env = layout.environment(&key);
        std::fs::create_dir_all(&env).unwrap();
        std::fs::write(env.join("file"), b"x").unwrap();
        // A finished environment: putting right leaves it where it is.
        let record = EnvRecord {
            key: key.clone(),
            kind: EnvKind::PythonUvLock,
            platform: Platform {
                os: "ubuntu".into(),
                os_version: "24.04".into(),
                arch: "x86_64".into(),
            },
            interpreter: Interpreter {
                version: "3.13".into(),
                path: "/usr/bin/python3".into(),
            },
            private_space_id: None,
            built_at: 0,
        };
        std::fs::write(
            env.join(RECORD_FILE),
            serde_json::to_string(&record).unwrap(),
        )
        .unwrap();
        let builder = EnvBuilder::new(layout, BuildSettings::default());
        CALLS.store(0, Ordering::SeqCst);
        STICK_AT.store(at, Ordering::SeqCst);
        stand_still_at_one_call();
        let answer = builder.remove(&key, None, &LocalRunner).await;
        let calls = CALLS.load(Ordering::SeqCst);
        if let Err(e) = answer {
            if e.message.contains("cannot move the environment aside") {
                kept |= env.join("file").exists();
            }
            messages.push(e.message);
        }
        // The call that stood still returns before the next one is made.
        tokio::time::sleep(LIMIT * 3).await;
        if at >= calls {
            break;
        }
    }
    assert!(
        messages
            .iter()
            .any(|m| m.contains("cannot move the environment aside")),
        "no call stood still at the rename: {messages:?}"
    );
    assert!(
        kept,
        "the environment was moved although the call did not answer"
    );
}
