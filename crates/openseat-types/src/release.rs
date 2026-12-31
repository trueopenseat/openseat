//! How releases are compared (stage 5, C105).

/// The serial number of this release. It is raised by one in every
/// release that the two-release rule counts: a node does not join a
/// cluster while a member that is not ended is more than one serial away
/// from its own. The release list of the upgrade guide says which release
/// has which serial.
///
/// Every release before the first with several nodes counts as serial 1.
pub const SERIAL: u32 = 2;

/// The serial of the first release whose members build and start
/// `rust_cargo` environments (RS4, RS5). It is frozen: a plain number, which
/// no later release changes. It can never be greater than [`SERIAL`].
pub const RUST_KINDS_SERIAL: u32 = 1;

/// The serial of the first release whose members read custom roles (AC5).
/// It is frozen: a plain number, which no later release changes.
pub const ROLES_SERIAL: u32 = 1;

/// The serial of the first release whose members read a token's permission
/// and role entries (AC6). It is frozen: a plain number, which no later
/// release changes.
pub const TOKEN_SCOPES_SERIAL: u32 = 1;

/// The serial of the first release whose members know the kind
/// `prebuilt_binary` and the permission `space.deploy_binary` (RS6). It is
/// a plain number and does not follow [`SERIAL`]: the last parts of RS6
/// arrive in builds of serial 2, before any release of that serial. The
/// value fails open: one that is too low lets a deployment pass while a
/// member runs a release that does not know the kind or does not ask for the
/// permission. So a release of serial 2 must have all of RS6; if RS6 comes
/// later, its release step raises this number to that release's serial, and
/// nothing else reminds of it. No release after that changes it. It can
/// never be greater than `SERIAL`.
pub const PREBUILT_KINDS_SERIAL: u32 = 2;

/// The serial of the first release whose members build and start
/// `elixir_mix` environments (EL-20). It is a plain number and does not
/// follow [`SERIAL`]: the pieces of EL3 to EL5 arrive in builds of serial 2,
/// before any release of that serial. The value fails open, as
/// [`PREBUILT_KINDS_SERIAL`] does: one that is too low lets a deployment pass
/// while a member runs a release that does not know the kind. So a release of
/// serial 2 must have all of them; if they come later, its release step raises
/// this number to that release's serial, and nothing else reminds of it. No
/// release after that changes it. It can never be greater than `SERIAL`.
pub const ELIXIR_KINDS_SERIAL: u32 = 2;

/// The serial of the first release whose members know galaxies (DL-6). It
/// is frozen: a plain number, which no later release changes.
pub const GALAXIES_SERIAL: u32 = 2;

/// The marker of a build that reads the serial from the environment. It is
/// in the binary of such a build, whatever crate turned the feature on, so
/// that the release scripts, which look for it, refuse the binary.
#[cfg(feature = "test-serial")]
#[used]
pub static TEST_SERIAL_MARKER: &str = "OPENSEAT-TEST-SERIAL-BUILD: this build takes the release \
     serial from OPENSEAT_TEST_SERIAL; no release is built so";

/// The serial this binary compares by. It is [`SERIAL`]; a build with the
/// feature `test-serial` (the tests and the harness only: no release has
/// it) takes it from `OPENSEAT_TEST_SERIAL` when that is set, so that a
/// test can stand a binary for the release before or after this one.
pub fn serial() -> u32 {
    #[cfg(feature = "test-serial")]
    if std::hint::black_box(TEST_SERIAL_MARKER).is_empty() {
        return 0;
    }
    #[cfg(feature = "test-serial")]
    if let Some(n) = std::env::var("OPENSEAT_TEST_SERIAL")
        .ok()
        .and_then(|v| v.trim().parse().ok())
    {
        return n;
    }
    SERIAL
}

/// Which way a release is more than one serial away from another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Away {
    /// `theirs` is more than one serial below `ours`.
    Behind,
    /// `theirs` is more than one serial above `ours`.
    Ahead,
}

/// Whether a release of serial `theirs` is more than one away from one of
/// serial `ours`, in either direction (C13, C105): two releases are "one
/// away" when their serials differ by one, and a node does not join while
/// a member that is not ended is more than that away from it. The joining
/// transaction and `check --upgrade` both ask this.
pub fn away(ours: u32, theirs: u32) -> Option<Away> {
    let (ours, theirs) = (i64::from(ours), i64::from(theirs));
    if theirs < ours - 1 {
        Some(Away::Behind)
    } else if theirs > ours + 1 {
        Some(Away::Ahead)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A serial that followed [`SERIAL`] would rise with it: one live node of
    /// the release before would then stop what it understands.
    #[test]
    fn the_serials_of_what_is_built_are_plain_numbers() {
        for (what, serial) in [
            ("RUST_KINDS_SERIAL", RUST_KINDS_SERIAL),
            ("ROLES_SERIAL", ROLES_SERIAL),
            ("TOKEN_SCOPES_SERIAL", TOKEN_SCOPES_SERIAL),
        ] {
            assert_eq!(serial, 1, "{what}");
        }
        for (what, serial) in [
            ("PREBUILT_KINDS_SERIAL", PREBUILT_KINDS_SERIAL),
            ("GALAXIES_SERIAL", GALAXIES_SERIAL),
            ("ELIXIR_KINDS_SERIAL", ELIXIR_KINDS_SERIAL),
        ] {
            assert_eq!(serial, 2, "{what}");
        }
    }

    #[test]
    fn the_serial_of_token_scopes_is_not_above_this_release() {
        assert_eq!(TOKEN_SCOPES_SERIAL.max(SERIAL), SERIAL);
    }

    #[test]
    fn the_serial_of_uploaded_programs_is_not_above_this_release() {
        assert_eq!(PREBUILT_KINDS_SERIAL.max(SERIAL), SERIAL);
    }

    #[test]
    fn the_serial_of_galaxies_is_not_above_this_release() {
        assert_eq!(GALAXIES_SERIAL.max(SERIAL), SERIAL);
    }

    #[test]
    fn the_serial_of_elixir_is_not_above_this_release() {
        assert_eq!(ELIXIR_KINDS_SERIAL.max(SERIAL), SERIAL);
    }

    #[test]
    fn two_releases_are_one_away_when_their_serials_differ_by_one() {
        assert_eq!(away(5, 5), None);
        assert_eq!(away(5, 4), None);
        assert_eq!(away(5, 6), None);
        assert_eq!(away(5, 3), Some(Away::Behind));
        assert_eq!(away(5, 7), Some(Away::Ahead));
        assert_eq!(away(0, 1), None);
        assert_eq!(away(0, 2), Some(Away::Ahead));
        assert_eq!(away(1, 0), None);
    }
}
