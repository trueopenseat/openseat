//! What a panic inside the SAML library prints (stage 3c, M1 of the review
//! of 3c.1-A): one fixed line, never the panic's payload; any other panic
//! goes to the hook before. One test, since the hook is the process's.

use openseat_auth::saml::{PANIC_LINE, inside_library, panic_hook};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

#[test]
fn a_panic_in_the_library_prints_one_fixed_line() {
    let written = Arc::new(Mutex::new(Vec::<String>::new()));
    let previous = Arc::new(Mutex::new(Vec::<String>::new()));
    let to_written = Arc::clone(&written);
    let to_previous = Arc::clone(&previous);
    let before = panic::take_hook();
    panic::set_hook(Box::new(panic_hook(
        move |line| to_written.lock().unwrap().push(line.to_owned()),
        Box::new(move |info| {
            let payload = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .unwrap_or_default();
            to_previous.lock().unwrap().push(payload.to_owned());
        }),
    )));

    let secret = "<saml:NameID>member-0042</saml:NameID>";
    let inside = panic::catch_unwind(AssertUnwindSafe(|| {
        inside_library(|| panic!("{secret}"));
    }));
    // The flag is down again after the unwind.
    let outside = panic::catch_unwind(|| panic!("outside the library"));
    // A nested call leaves the flag as it found it.
    let nested = panic::catch_unwind(AssertUnwindSafe(|| {
        inside_library(|| inside_library(|| ()));
        panic!("after the library returned");
    }));

    panic::set_hook(before);
    assert!(inside.is_err() && outside.is_err() && nested.is_err());
    assert_eq!(*written.lock().unwrap(), [PANIC_LINE]);
    assert!(!PANIC_LINE.contains("member"));
    assert_eq!(
        *previous.lock().unwrap(),
        ["outside the library", "after the library returned"]
    );
}
