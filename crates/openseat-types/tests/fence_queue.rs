//! A call on the data directory that waited in the pool's queue asks the
//! gate of `hub.lock` again when its thread begins it (stage 6, piece
//! 6.4-D; C89): the window may have closed while it waited. A process of
//! its own: the gate and the pool are the process's.

#![cfg(unix)]

use openseat_types::fence::{self, BootClock, Fence};
use openseat_types::shared::{THREADS, files};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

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
        std::thread::park_timeout(Duration::from_millis(20));
    }
}

#[test]
fn a_queued_call_does_not_begin_once_the_window_closed_while_it_waited() {
    let at = Arc::new(AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let clock: BootClock = Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst)));
    let fence = Fence::new("hub.lock", clock);
    fence::install(&fence);
    fence.confirmed(fence.now());

    // Every thread of the pool is busy until told otherwise.
    let (release, held) = mpsc::channel::<()>();
    let held = Arc::new(std::sync::Mutex::new(held));
    let mut busy = Vec::new();
    for _ in 0..THREADS {
        let held = Arc::clone(&held);
        busy.push(std::thread::spawn(move || {
            let _ = files::call_blocking(move || {
                // One waits at a time; the others follow when it is let go.
                let _ = held.lock().unwrap().recv();
                Ok(())
            });
        }));
    }
    std::thread::sleep(Duration::from_millis(300));

    // Within the window the call is accepted at its issue and queues.
    let ran = Arc::new(AtomicBool::new(false));
    let queued = {
        let ran = Arc::clone(&ran);
        std::thread::spawn(move || {
            block_on(files::call(move || {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            }))
        })
    };
    let ran_long = Arc::new(AtomicBool::new(false));
    let queued_long = {
        let ran_long = Arc::clone(&ran_long);
        std::thread::spawn(move || {
            block_on(files::long(move || {
                ran_long.store(true, Ordering::SeqCst);
                Ok(())
            }))
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    assert!(!ran.load(Ordering::SeqCst), "it queued behind busy threads");

    // The window closes while it waits; then the threads are free.
    at.fetch_add(20_000, Ordering::SeqCst);
    drop(release);
    for thread in busy {
        thread.join().unwrap();
    }
    let refused = queued.join().unwrap().unwrap_err();
    assert!(files::is_shut(&refused), "{refused}");
    assert!(!ran.load(Ordering::SeqCst), "its work never began");
    let refused = queued_long.join().unwrap().unwrap_err();
    assert!(files::is_shut(&refused), "{refused}");
    assert!(!ran_long.load(Ordering::SeqCst));
}
