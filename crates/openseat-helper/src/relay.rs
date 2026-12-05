//! The relay of a build unit: `openseat-helper relay PORT SOCKET -- COMMAND`.
//!
//! The relay itself is `openseat_shim::relay`: it moved there so that the
//! `podman` kind's shim and the helper share one reviewed copy (stage 4,
//! C107). What stays here is the helper's own checks, which the relay runs
//! through its seam: before it listens, that it does not run as root
//! (`launch::check_user`).

use std::ffi::OsString;
use std::io;

pub use openseat_shim::relay::{Asked, Step, arguments, serve};

/// The helper's checks around the relay.
pub struct HelperChecks;

impl openseat_shim::relay::Checks for HelperChecks {
    fn program(&self) -> &str {
        "openseat-helper"
    }

    fn before(&self) -> io::Result<()> {
        crate::launch::check_user(rustix::process::getuid().as_raw()).map_err(io::Error::other)
    }
}

/// Runs the command with the relay beside it. Returns the exit status to
/// end with: the command's own, or 126 when it could not be run.
pub fn run(args: &[OsString]) -> u8 {
    openseat_shim::relay::run(args, &HelperChecks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_shim::relay::ended_with;

    #[test]
    fn the_relay_runs_nothing_as_root_and_ends_with_its_commands_status() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        if rustix::process::getuid().is_root() {
            assert_eq!(run(&args(&["3128", "/s", "--", "/bin/true"])), 126);
        }
        assert_eq!(run(&args(&["3128"])), 2);
    }

    #[test]
    fn only_a_failed_step_ends_the_relay_with_a_status_of_the_steps_range() {
        // The part of this test that knows the helper's statuses; the
        // rest moved with the relay to `openseat_shim::relay`.
        // The statuses with which systemd ends a unit it could not set
        // up are not the relay's to change, and none of them names a
        // step: a unit that failed at set-up is not a failed step.
        for systemds in 200..=245u8 {
            assert_eq!(ended_with(systemds, None), systemds);
            assert!(
                crate::systemd::setup_failure(i32::from(systemds)).is_some() || systemds > 243,
                "{systemds}"
            );
            let named =
                openseat_types::helper_protocol::failed_build_step(Some(i32::from(systemds)), 8);
            assert_eq!(named, None, "{systemds}");
        }
        for step in 1..=8 {
            let status = ended_with(1, Some(step));
            assert_eq!(crate::systemd::setup_failure(i32::from(status)), None);
        }
        for status in 1..=255u8 {
            let named = openseat_types::helper_protocol::failed_build_step(
                Some(i32::from(ended_with(status, None))),
                8,
            );
            assert_eq!(named, None, "{status}");
        }
    }

    #[test]
    fn the_relay_says_what_the_helper_protocol_says() {
        use openseat_shim::relay::{MAX_STEPS, STEP_MARK, STEP_STATUS_BASE, step_program_name};
        use openseat_types::helper_protocol as protocol;
        assert_eq!(STEP_MARK, protocol::BUILD_STEP_MARK);
        assert_eq!(STEP_STATUS_BASE, protocol::BUILD_STEP_STATUS_BASE);
        assert_eq!(
            usize::try_from(MAX_STEPS).unwrap(),
            openseat_types::plan::MAX_BUILD_STEPS
        );
        for command in [
            &[][..],
            &["/usr/bin/make".to_owned(), "all".to_owned()],
            &["relative/π\n\"x\"".to_owned()],
            &["a".repeat(200)],
            &["/ends/with/".to_owned()],
        ] {
            assert_eq!(
                step_program_name(command),
                protocol::step_program_name(command),
                "{command:?}"
            );
        }
        // A failed step's status is the one the Hub reads as that step.
        for step in 1..=MAX_STEPS {
            let status = ended_with(1, Some(step));
            assert_eq!(
                protocol::failed_build_step(Some(i32::from(status)), 8),
                Some(usize::try_from(step).unwrap())
            );
        }
    }
}
