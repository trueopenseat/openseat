//! `shim`, installed as `/usr/lib/openseat/shim` and mounted read-only
//! into every container of the `podman` kind as its entrypoint (C82, C93).
//! Its command line is the contract with the Hub:
//!
//! ```text
//! shim exec --env <dir>/env --log <file> [--deadline <secs>] [--exit <dir>/exit] -- <command...>
//! shim relay [--socket <proxy socket> --port 3128] --log <file> [--exit ...] -- <build command...>
//! shim take-program --from <file> --env <tree> --name <bin> --max-bytes <n>
//! shim maint empty <tree> | clear <tree> [<uid>] | mkdir <path> <uid> <gid> <mode> | check-dir <path> <uid> <gid> <mode>
//!          | owns <path> <uid> <gid> [<name> <uid> <gid>]... | remove <parent> <name>
//!          | finish-build <tree> | pack <tree> <archive> | unpack <archive> <tree> <uid> <gid>
//! shim probe [--out <file>] ids <dir> | open <path>... | write <path>... | alloc <MiB> | fork <n> | cpu
//!          | connect <socket>... | net <addr:port>... | links | userns | limits
//!          | procs | signal | stay <s> | seq <probe> [+ <probe>]...
//! shim cargo-credential <name>
//! shim selftest [--out <file>] [--interpreter <path>...] [--tool <path>...]
//! shim selftest [--out <file>] --programs [--toolchain <cargo>...] [--library-dir <dir>...]
//!               [--linker <path>...] [--config <path>...] [--certificates <path>...]
//! ```
//!
//! Each mode is described in its module. Status 2 means the command line
//! was not understood. Every mode first closes the descriptors above 2 it
//! inherited; the modes that run a command (`exec`, `relay`, `selftest`)
//! then block the signals they pass on to it (`signals`). The modes that
//! run something beside the shim (`exec`, `relay`, `selftest`, `probe`)
//! make it not dumpable first, before any child exists. They start the
//! command through the internal mode `shim start -- <command...>`, which
//! unblocks the signals and then becomes the command. The binary is static (musl) and built with
//! `panic = "abort"`; it is written not to panic on anything it reads.

use openseat_shim::{cargo_credential, exec, launcher, signals, take_program};
use std::ffi::OsString;
use std::process::ExitCode;

mod maint;
mod probe;
mod programs;
mod selftest;

/// JSON text for the modes that print an object.
mod json {
    /// `text` as a JSON string, quotes included.
    pub fn string(text: &str) -> String {
        let mut out = String::with_capacity(text.len() + 2);
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || c == '\u{7f}' => {
                    out.push_str(&format!("\\u{:04x}", c as u32))
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn a_string_is_escaped() {
            assert_eq!(
                super::string("a\"b\\c\n\u{1}é"),
                "\"a\\\"b\\\\c\\n\\u0001é\""
            );
        }
    }
}

const USAGE: &str = "usage: shim exec|relay|take-program|maint|probe|selftest|cargo-credential ...; see the shim's documentation";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some((mode, rest)) = args.split_first() else {
        eprintln!("openseat-shim: {USAGE}");
        return ExitCode::from(2);
    };
    signals::close_inherited();
    // The modes that run something beside the shim: not dumpable, so that
    // a process of the same user cannot trace the shim or read its memory
    // (`exec` makes the command dumpable again, which is right for it).
    if matches!(mode.to_str(), Some("exec" | "relay" | "selftest" | "probe"))
        && let Err(e) =
            rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
    {
        eprintln!("openseat-shim: cannot make itself not dumpable: {e}");
        return ExitCode::from(126);
    }
    if matches!(mode.to_str(), Some("exec" | "relay" | "selftest"))
        && let Err(e) = signals::block()
    {
        eprintln!("openseat-shim: cannot block the signals it passes on: {e}");
        return ExitCode::from(126);
    }
    let status = match mode.to_str() {
        Some("exec") => exec::exec(rest),
        Some("relay") => exec::relay(rest),
        Some("take-program") => take_program::run(rest),
        Some("maint") => maint::run(rest),
        Some("probe") => probe::run(rest),
        Some("selftest") => selftest::run(rest),
        Some("cargo-credential") => cargo_credential::run(rest),
        // Internal: how `exec`, `relay` and `selftest` start a command.
        Some("start") => signals::start(rest),
        // Internal: how the launcher of a content pod starts a command and
        // learns what the kernel answered when it cannot.
        Some("start-reporting") => launcher::start_reporting(rest),
        _ => {
            eprintln!(
                "openseat-shim: `{}` is not a mode; {USAGE}",
                mode.to_string_lossy()
            );
            2
        }
    };
    ExitCode::from(status)
}
