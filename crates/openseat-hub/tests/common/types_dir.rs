//! Where a test puts a directory of content types.
//!
//! The Hub uses such a directory only if it and every directory above it
//! belong to root or to the Hub's user and can be written by nobody
//! else. A test's Hub runs as the user of the test. This file is shared
//! by the unit tests of `content_dir` and by the test programs.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

/// Why a Hub of user `uid` would not use a directory below `base`, if it
/// would not: the first directory on the way that fails the rule.
fn refused(base: &Path, uid: u32) -> Option<String> {
    for dir in base.ancestors() {
        let meta = match std::fs::metadata(dir) {
            Ok(meta) => meta,
            Err(e) => return Some(format!("{} cannot be examined ({e})", dir.display())),
        };
        if meta.uid() != 0 && meta.uid() != uid {
            return Some(format!(
                "{} belongs to uid {}, and the tests run as uid {uid}",
                dir.display(),
                meta.uid()
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Some(format!(
                "{} can be written by other users (mode {:o})",
                dir.display(),
                meta.mode() & 0o7777
            ));
        }
    }
    None
}

/// A new directory, mode 0755, that a Hub running as this test's user
/// accepts as its directory of content types. It is removed when the
/// value is dropped.
///
/// For root: below `/run`, which belongs to root; the build directory
/// may belong to the user who started the build, whom a Hub of root
/// rightly does not trust. For the neutral suite on the systemd backend
/// (`OPENSEAT_TEST_BACKEND=systemd`): below `/run/openseat-test-types`,
/// which `scripts/host-tests.sh` makes for the Hub's user, since the build
/// directory there is another user's; on the podman backend: below
/// `/run/openseat-podman-test-types`, which `tests/research/podman-43f.sh`
/// makes, a directory of its own so that the two scripts never remove
/// each other's. For another user: beside the test
/// program. If a directory above that belongs to a third user or is open
/// to others, the test fails and says which.
pub fn new() -> tempfile::TempDir {
    let uid = rustix::process::getuid().as_raw();
    let backend = std::env::var("OPENSEAT_TEST_BACKEND");
    let base = if uid == 0 {
        Path::new("/run").to_path_buf()
    } else if backend.as_deref() == Ok("systemd") {
        Path::new("/run/openseat-test-types").to_path_buf()
    } else if backend.as_deref() == Ok("podman") {
        Path::new("/run/openseat-podman-test-types").to_path_buf()
    } else {
        std::env::current_exe()
            .expect("the test program has a path")
            .parent()
            .expect("the test program is in a directory")
            .to_path_buf()
    };
    if let Some(why) = refused(&base, uid) {
        panic!(
            "this test needs a directory of content types that the Hub would use, and none can \
             be made below {}: {why}. Run the tests as the owner of the build directory, or as \
             root",
            base.display()
        );
    }
    let dir = tempfile::Builder::new()
        .prefix("openseat-test-types")
        .tempdir_in(&base)
        .unwrap_or_else(|e| panic!("no directory could be made in {} ({e})", base.display()));
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
        .expect("the new directory's mode can be set");
    dir
}
