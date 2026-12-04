//! What a panic of the SAML library prints.
//!
//! [`super::Setup::consume`] catches a panic of the library and refuses the
//! response. The process's panic hook runs before that, and the default one
//! prints the panic's payload, which may quote the document: an attacker
//! writes the document, and a response is a credential until it expires.
//! The hook of [`install_panic_hook`] prints one fixed line instead while
//! the library runs, and leaves every other panic to the hook before it.

use std::cell::Cell;
use std::panic::PanicHookInfo;
use std::sync::Once;

/// The one line printed for a panic inside the library.
pub const PANIC_LINE: &str = "SAML library panicked; the response was refused";

thread_local! {
    static IN_LIBRARY: Cell<bool> = const { Cell::new(false) };
}

/// Marks the current thread as running the library until dropped, also
/// when the library unwinds.
struct Inside {
    was: bool,
}

impl Inside {
    fn enter() -> Inside {
        Inside {
            was: IN_LIBRARY.with(|flag| flag.replace(true)),
        }
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        IN_LIBRARY.with(|flag| flag.set(self.was));
    }
}

/// Runs `f` as the library's code: a panic inside it is reported by the
/// hook with [`PANIC_LINE`] only.
pub(crate) fn in_library<R>(f: impl FnOnce() -> R) -> R {
    let _inside = Inside::enter();
    f()
}

/// For tests: [`in_library`], to make a panic where the library would.
#[cfg(any(test, feature = "testing"))]
pub fn inside_library<R>(f: impl FnOnce() -> R) -> R {
    in_library(f)
}

/// A panic hook that writes [`PANIC_LINE`] with `write` for a panic inside
/// the library, and calls `previous` for any other.
pub fn panic_hook(
    write: impl Fn(&str) + Send + Sync + 'static,
    previous: Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>,
) -> impl Fn(&PanicHookInfo<'_>) + Send + Sync + 'static {
    move |info| {
        if IN_LIBRARY.with(Cell::get) {
            write(PANIC_LINE);
        } else {
            previous(info);
        }
    }
}

/// Installs [`panic_hook`] in front of the process's hook, writing to
/// standard error. The Hub calls it at start; a second call does nothing.
pub fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(panic_hook(|line| eprintln!("{line}"), previous)));
    });
}
