//! The first program of an instance's unit: reads the instance's
//! environment from standard input and runs the application with it.
//!
//! This is how an instance gets its environment, secrets included, without
//! any of it being a unit property. The helper opens the Hub's environment
//! file itself, without following a link, and passes the open file to
//! systemd as the unit's standard input. systemd never resolves the file's
//! path, so nobody can swap the file for a link to another one between the
//! helper's check and the start.
//!
//! This code runs inside the sandbox, as the instance's user, with no
//! privilege. Verified under systemd 255 (experiment E1, and
//! `tests/host_systemd.rs`).

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::process::{Command, Stdio};

/// The largest environment file accepted.
pub const MAX_ENVIRONMENT: u64 = 1024 * 1024;

fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && !name[0].is_ascii_digit()
        && name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// Reads an environment file: `NAME=value` entries, each ended by a NUL.
/// A value may hold any other byte. A file that was cut short, a name that
/// is not a variable name and a name given twice are errors.
pub fn parse_environment(bytes: &[u8]) -> Result<Vec<(String, OsString)>, String> {
    if bytes.len() as u64 > MAX_ENVIRONMENT {
        return Err(format!(
            "the environment file is larger than {MAX_ENVIRONMENT} bytes"
        ));
    }
    if !bytes.is_empty() && !bytes.ends_with(&[0]) {
        return Err("the environment file does not end with a complete entry".to_owned());
    }
    let mut out: Vec<(String, OsString)> = Vec::new();
    for entry in bytes.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some(at) = entry.iter().position(|b| *b == b'=') else {
            return Err("an entry of the environment file has no `=`".to_owned());
        };
        let (name, value) = (&entry[..at], &entry[at + 1..]);
        if !valid_name(name) {
            return Err(format!(
                "`{}` is not a valid environment variable name",
                String::from_utf8_lossy(name).escape_debug()
            ));
        }
        let name = String::from_utf8_lossy(name).into_owned();
        if out.iter().any(|(n, _)| *n == name) {
            return Err(format!("`{name}` is set twice in the environment file"));
        }
        out.push((name, OsString::from_vec(value.to_vec())));
    }
    Ok(out)
}

/// Whether the launcher may run as this user. It never runs anything as
/// root: a unit without a user is a mistake of the helper, and this stops
/// it from becoming a root process running a publisher's code.
pub fn check_user(uid: u32) -> Result<(), String> {
    if uid == 0 {
        return Err("the launcher does not run a command as root".to_owned());
    }
    Ok(())
}

/// The application's command, with exactly the environment of the file
/// and nothing inherited, and with standard input closed.
pub fn command(environment: &[u8], argv: &[OsString]) -> Result<Command, String> {
    let variables = parse_environment(environment)?;
    let Some((program, arguments)) = argv.split_first() else {
        return Err("no command was given".to_owned());
    };
    let mut command = Command::new(program);
    command
        .args(arguments)
        .env_clear()
        .envs(variables)
        .stdin(Stdio::null());
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_application_gets_exactly_the_environment_of_the_file() {
        let file = b"API_KEY=s3cret\nwith a line break and $HOME and \"quotes\"\0EMPTY=\0PATH=/usr/bin:/bin\0";
        let argv: Vec<OsString> = vec!["env".into(), "-0".into()];
        let output = command(file, &argv).unwrap().output().unwrap();
        assert!(output.status.success());
        let mut seen: Vec<&[u8]> = output
            .stdout
            .split(|b| *b == 0)
            .filter(|e| !e.is_empty())
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [
                &b"API_KEY=s3cret\nwith a line break and $HOME and \"quotes\""[..],
                b"EMPTY=",
                b"PATH=/usr/bin:/bin",
            ]
        );
    }

    #[test]
    fn standard_input_is_closed_so_the_file_cannot_be_read_again() {
        let argv: Vec<OsString> = vec!["/bin/cat".into()];
        let output = command(b"A=1\0", &argv).unwrap().output().unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
    }

    #[test]
    fn a_damaged_environment_file_is_refused() {
        for bytes in [
            &b"A=1"[..],
            b"A=1\0B",
            b"noequals\0",
            b"1A=x\0",
            b"A B=x\0",
            b"=x\0",
            b"A=1\0A=2\0",
            b"A-B=1\0",
        ] {
            assert!(parse_environment(bytes).is_err(), "{bytes:?}");
        }
        assert_eq!(parse_environment(b"").unwrap(), []);
        let big = vec![b'A'; MAX_ENVIRONMENT as usize + 1];
        assert!(parse_environment(&big).is_err());
    }

    #[test]
    fn nothing_runs_as_root_and_nothing_runs_without_a_command() {
        assert!(check_user(0).is_err());
        assert!(check_user(61200).is_ok());
        assert!(command(b"", &[]).is_err());
    }
}
