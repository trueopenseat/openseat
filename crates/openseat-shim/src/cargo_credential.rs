//! `shim cargo-credential <name>`: the token of a private Cargo registry,
//! for the fetch step of a Rust build.
//!
//! The helper gives the fetch unit the token as a systemd credential named
//! `cargo-registry-<name>`; systemd shows it in `$CREDENTIALS_DIRECTORY`,
//! readable by the unit's user alone. This mode prints that file to
//! standard output, so that Cargo can take it as the registry's token. It
//! ends 0 when it printed it, 1 when the credential is missing or cannot
//! be read, and 2 when the command line is not understood.

use rustix::fs::{FileType, Mode, OFlags};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::PathBuf;

/// The most bytes of a token that are read.
pub const MAX_TOKEN_BYTES: usize = 4096;

/// Whether `name` is a Cargo name that can name a registry: 1 to 64
/// letters, digits, `_` or `-`, and not starting with `-`.
pub fn is_registry_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The mode, as a function of its arguments (`<name>`), the credentials
/// directory and the two outputs.
pub fn run_with(
    args: &[OsString],
    credentials_dir: Option<&OsStr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let [name] = args else {
        let _ = writeln!(err, "openseat-shim: usage: shim cargo-credential <name>");
        return 2;
    };
    let Some(name) = name.to_str().filter(|n| is_registry_name(n)) else {
        let _ = writeln!(
            err,
            "openseat-shim: the registry's name is not a Cargo name"
        );
        return 2;
    };
    let Some(dir) = credentials_dir.filter(|d| !d.is_empty()) else {
        let _ = writeln!(
            err,
            "openseat-shim: there is no credentials directory; the build was not given the token of `{name}`"
        );
        return 1;
    };
    let mut path = PathBuf::from(dir);
    path.push(format!("cargo-registry-{name}"));
    match read_token(&path) {
        Ok(token) => {
            if out.write_all(&token).and_then(|()| out.flush()).is_err() {
                let _ = writeln!(err, "openseat-shim: cannot write the token");
                return 1;
            }
            0
        }
        Err(why) => {
            let _ = writeln!(err, "openseat-shim: the token of `{name}`: {why}");
            1
        }
    }
}

/// The mode, as the binary runs it.
pub fn run(args: &[OsString]) -> u8 {
    let dir = std::env::var_os("CREDENTIALS_DIRECTORY");
    run_with(
        args,
        dir.as_deref(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

/// The content of the credential, without the one newline that ends it.
fn read_token(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        rustix::io::Errno::NOENT => "it was not given to this step".to_owned(),
        e => format!("cannot open it: {e}"),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| format!("cannot look at it: {e}"))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err("it is not a regular file".to_owned());
    }
    let mut file = std::fs::File::from(fd);
    let mut token = Vec::new();
    Read::take(&mut file, MAX_TOKEN_BYTES as u64 + 1)
        .read_to_end(&mut token)
        .map_err(|e| format!("cannot read it: {e}"))?;
    if token.len() > MAX_TOKEN_BYTES {
        return Err(format!("it is longer than {MAX_TOKEN_BYTES} bytes"));
    }
    if token.ends_with(b"\n") {
        token.pop();
        if token.ends_with(b"\r") {
            token.pop();
        }
    }
    if token.is_empty() {
        return Err("it is empty".to_owned());
    }
    // A token is one line of printable text; the name is never echoed back
    // with it.
    if token.iter().any(|b| *b < 0x20 || *b == 0x7f) {
        return Err("it holds more than one line or a control character".to_owned());
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_in(dir: Option<&std::path::Path>, name: &str) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let status = run_with(
            &[OsString::from(name)],
            dir.map(std::path::Path::as_os_str),
            &mut out,
            &mut err,
        );
        (
            status,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn the_credential_provider_prints_the_token_from_the_credentials_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cargo-registry-corp"), "secret\n").unwrap();
        let (status, out, err) = run_in(Some(dir.path()), "corp");
        assert_eq!((status, out.as_str(), err.as_str()), (0, "secret", ""));
        // Without the file, and without the directory: status 1, a message, no token.
        let (status, out, err) = run_in(Some(dir.path()), "other");
        assert_eq!(status, 1);
        assert!(out.is_empty() && err.contains("`other`"), "{err}");
        let (status, out, err) = run_in(None, "corp");
        assert_eq!(status, 1);
        assert!(
            out.is_empty() && err.contains("credentials directory"),
            "{err}"
        );
        // A name that is not a Cargo name: status 2, and nothing is read.
        for bad in ["../x", "a/b", "-x", "", "a b", "x\n", &"a".repeat(65)] {
            let (status, out, _) = run_in(Some(dir.path()), bad);
            assert_eq!((status, out.as_str()), (2, ""), "{bad:?}");
        }
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_with(&[], Some(dir.path().as_os_str()), &mut out, &mut err),
            2
        );
    }

    #[test]
    fn a_credential_that_is_a_link_too_long_or_not_a_line_is_not_printed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cargo-registry-corp");
        std::fs::write(&file, "x".repeat(MAX_TOKEN_BYTES + 1)).unwrap();
        assert_eq!(run_in(Some(dir.path()), "corp").0, 1);
        std::fs::write(&file, "x".repeat(MAX_TOKEN_BYTES)).unwrap();
        assert_eq!(run_in(Some(dir.path()), "corp").0, 0);
        for bad in ["", "\n", "a\nb\n", "a\u{1}b"] {
            std::fs::write(&file, bad).unwrap();
            let (status, out, _) = run_in(Some(dir.path()), "corp");
            assert_eq!((status, out.as_str()), (1, ""), "{bad:?}");
        }
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", &file).unwrap();
        assert_eq!(run_in(Some(dir.path()), "corp").0, 1);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(run_in(Some(dir.path()), "corp").0, 1);
    }
}
