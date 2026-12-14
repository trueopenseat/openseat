//! The accounts' records are readable by everyone under the umask of the
//! helper's units (`UMask=0077`). A test program of its own: the umask is
//! the process's, and no other test may run meanwhile.

use openseat_helper::users::ensure_account;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn mode(path: &std::path::Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

#[test]
fn records_are_readable_by_everyone_whatever_the_umask() {
    let before = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let db = dir.path().join("userdb");
    ensure_account(&db, &openseat_types::paths::Prefix::default(), 61310).unwrap();
    assert_eq!(mode(&db), 0o755, "the directory is made 0755");
    for name in ["openseat-u61310.user", "openseat-u61310.group"] {
        assert_eq!(mode(&db.join(name)), 0o644, "{name}");
    }
    // A record an earlier release left at 0600, with the same content, is
    // made readable when the account is written again.
    let user = db.join("openseat-u61310.user");
    std::fs::set_permissions(&user, std::fs::Permissions::from_mode(0o600)).unwrap();
    ensure_account(&db, &openseat_types::paths::Prefix::default(), 61310).unwrap();
    assert_eq!(mode(&user), 0o644);
    rustix::process::umask(before);
}
