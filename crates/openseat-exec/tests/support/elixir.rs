//! The Elixir a test builds with.
//!
//! A test that runs a real Elixir takes it from three variables, because
//! Elixir, Erlang and the directory with Hex and Rebar are installed each
//! by itself:
//!
//! | Variable | Names |
//! | --- | --- |
//! | `OPENSEAT_TEST_ELIXIR` | the program `elixir`, with `mix` beside it |
//! | `OPENSEAT_TEST_ERLANG` | the directory with `bin/erl` |
//! | `OPENSEAT_TEST_MIX_HOME` | the `MIX_HOME` with Hex and Rebar |

#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The line a test prints that ran without an Elixir.
pub const SKIPPED: &str = "skipped: no Elixir (set OPENSEAT_TEST_ELIXIR)";

/// An installed Elixir, as the variables name it: a link is not followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestElixir {
    /// The program `elixir`.
    pub elixir: PathBuf,
    /// The directory with `bin/erl`.
    pub erlang: PathBuf,
    /// The directory with Hex and Rebar.
    pub mix_home: PathBuf,
}

/// Reads the three variables with `var`. `None` when `OPENSEAT_TEST_ELIXIR`
/// is not set or empty; an error when it is set and something is missing, so
/// that a wrong path is never taken for "no Elixir".
pub fn find(var: impl Fn(&str) -> Option<OsString>) -> Result<Option<TestElixir>, String> {
    let named = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let Some(elixir) = named("OPENSEAT_TEST_ELIXIR") else {
        return Ok(None);
    };
    let beside = |name: &str| {
        named(name).ok_or_else(|| format!("`OPENSEAT_TEST_ELIXIR` is set and `{name}` is not"))
    };
    let found = TestElixir {
        erlang: beside("OPENSEAT_TEST_ERLANG")?,
        mix_home: beside("OPENSEAT_TEST_MIX_HOME")?,
        elixir,
    };
    let absolute_file = |name: &str, file: &Path| {
        if file.is_absolute() && file.is_file() {
            Ok(())
        } else {
            Err(format!("`{name}`: no file `{}`", file.display()))
        }
    };
    absolute_file("OPENSEAT_TEST_ELIXIR", &found.elixir)?;
    absolute_file("OPENSEAT_TEST_ELIXIR", &found.elixir.with_file_name("mix"))?;
    absolute_file("OPENSEAT_TEST_ERLANG", &found.erlang.join("bin/erl"))?;
    if !found.mix_home.is_absolute() || !found.mix_home.join("archives").is_dir() {
        return Err(format!(
            "`OPENSEAT_TEST_MIX_HOME`: no directory `{}`, where Hex is",
            found.mix_home.join("archives").display()
        ));
    }
    Ok(Some(found))
}

/// The Elixir of the tests, or `None` after the line that says the test is
/// skipped. With none named, the test fails unless
/// `OPENSEAT_SKIP_ELIXIR_TESTS=1`. A wrong path fails the test always.
pub fn elixir_toolchain(test: &str) -> Option<TestElixir> {
    match find(|name| std::env::var_os(name)) {
        Ok(Some(found)) => Some(found),
        Ok(None) if std::env::var("OPENSEAT_SKIP_ELIXIR_TESTS").as_deref() == Ok("1") => {
            eprintln!("{SKIPPED}: {test}");
            println!("{SKIPPED}");
            None
        }
        Ok(None) => panic!(
            "{test}: no Elixir; set OPENSEAT_TEST_ELIXIR, OPENSEAT_TEST_ERLANG and \
             OPENSEAT_TEST_MIX_HOME, or OPENSEAT_SKIP_ELIXIR_TESTS=1 to leave these tests out"
        ),
        Err(why) => panic!("{test}: {why}"),
    }
}
