//! The gate of `hub.lock` at the issue of every call on the data directory
//! (stage 6, piece 6.4-D; C89, M5). A process of its own: the gate is the
//! process's.

#![cfg(unix)]

use openseat_types::fence::{self, BootClock, Fence};
use openseat_types::shared::files;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Runs a future to its end in this thread: the crate has no runtime.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        std::thread::park_timeout(Duration::from_millis(50));
    }
}

/// A directory of its own under the system's temporary one.
fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("openseat-fence-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn no_call_on_the_data_directory_begins_while_the_gate_is_shut() {
    let dir = temp_dir();
    let at = Arc::new(AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let clock: BootClock = Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst)));
    let fence = Fence::new("hub.lock", clock);
    fence::install(&fence);
    fence.confirmed(fence.now());

    // Within the window a directory is made, as before.
    let made = dir.join("made");
    block_on(files::create_dir_all(&made)).unwrap();
    assert!(made.is_dir());

    // 20 s after the last confirmation was issued nothing begins: a
    // directory is neither made nor removed, a file not written.
    at.fetch_add(20_000, Ordering::SeqCst);
    let later = dir.join("later");
    let refused = block_on(files::create_dir_all(&later)).unwrap_err();
    assert!(files::is_shut(&refused), "{refused}");
    assert!(!files::is_stuck(&refused));
    assert!(
        refused.to_string().contains("last confirmed 20 s ago"),
        "{refused}"
    );
    assert!(!later.exists());
    assert!(files::is_shut(
        &block_on(files::remove_dir(&made)).unwrap_err()
    ));
    assert!(made.is_dir());
    let blocking = {
        let made = made.clone();
        files::call_blocking(move || std::fs::write(made.join("x"), b"x")).unwrap_err()
    };
    assert!(files::is_shut(&blocking));
    let long = block_on(files::long(|| Ok(()))).unwrap_err();
    assert!(files::is_shut(&long));
    assert!(!made.join("x").exists());

    // A lost lock keeps it shut although a confirmation succeeds again.
    fence.confirmed(fence.now());
    block_on(files::create_dir_all(&later)).unwrap();
    fence.lose("the write failed: Input/output error");
    fence.confirmed(fence.now());
    assert!(files::is_shut(
        &block_on(files::remove_dir(&later)).unwrap_err()
    ));

    // Once the Hub that holds the lock is gone, its gate shuts nothing.
    drop(fence);
    block_on(files::remove_dir(&later)).unwrap();
}
