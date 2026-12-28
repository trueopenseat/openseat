//! The answer systemd gives to `openat2` in a unit with
//! `RestrictSUIDSGID=yes`, for the tests of this crate and, by `#[path]`,
//! of the crates whose code runs in such units: `ENOSYS`, whatever the
//! arguments are, since a filter cannot read the mode in them.

use rustix::fs::{CWD, Mode, OFlags, ResolveFlags};
use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};

/// The number of `openat2`, the same on every architecture.
const OPENAT2: i64 = 437;

/// Puts the filter on this thread and on every thread and program it
/// starts from now on. It cannot be taken off.
pub fn install() {
    let arch = TargetArch::try_from(std::env::consts::ARCH).unwrap();
    let filter: BpfProgram = SeccompFilter::new(
        [(OPENAT2, Vec::new())].into(),
        SeccompAction::Allow,
        SeccompAction::Errno(rustix::io::Errno::NOSYS.raw_os_error().unsigned_abs()),
        arch,
    )
    .unwrap()
    .try_into()
    .unwrap();
    seccompiler::apply_filter(&filter).unwrap();
    let asked = rustix::fs::openat2(CWD, "/", OFlags::PATH, Mode::empty(), ResolveFlags::empty());
    assert_eq!(asked.unwrap_err(), rustix::io::Errno::NOSYS);
}

/// Runs `work` in a thread of its own that has the filter.
#[allow(dead_code)]
pub fn without_openat2<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        let ran = scope.spawn(|| {
            install();
            work()
        });
        ran.join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
