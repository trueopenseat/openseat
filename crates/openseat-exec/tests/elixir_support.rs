//! How the tests find an Elixir (`support/elixir.rs`). No Elixir is run
//! here, so none is needed.

#[path = "support/elixir.rs"]
mod elixir;

use elixir::{TestElixir, find};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

/// The files of an installation, all empty.
fn installed(dir: &Path) -> BTreeMap<&'static str, OsString> {
    for file in ["elixir/bin/elixir", "elixir/bin/mix", "erlang/bin/erl"] {
        let file = dir.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
    }
    std::fs::create_dir_all(dir.join("mix/archives")).unwrap();
    BTreeMap::from([
        (
            "OPENSEAT_TEST_ELIXIR",
            dir.join("elixir/bin/elixir").into_os_string(),
        ),
        ("OPENSEAT_TEST_ERLANG", dir.join("erlang").into_os_string()),
        ("OPENSEAT_TEST_MIX_HOME", dir.join("mix").into_os_string()),
    ])
}

fn look(vars: &BTreeMap<&'static str, OsString>) -> Result<Option<TestElixir>, String> {
    find(|name| vars.get(name).cloned())
}

#[test]
fn an_installed_elixir_is_found_where_the_variables_say() {
    let dir = tempfile::tempdir().unwrap();
    let vars = installed(dir.path());
    assert_eq!(
        look(&vars),
        Ok(Some(TestElixir {
            elixir: dir.path().join("elixir/bin/elixir"),
            erlang: dir.path().join("erlang"),
            mix_home: dir.path().join("mix"),
        }))
    );
}

#[test]
fn without_the_variable_there_is_no_elixir() {
    let dir = tempfile::tempdir().unwrap();
    let mut vars = installed(dir.path());
    vars.insert("OPENSEAT_TEST_ELIXIR", OsString::new());
    assert_eq!(look(&vars), Ok(None));
    vars.remove("OPENSEAT_TEST_ELIXIR");
    assert_eq!(look(&vars), Ok(None));
}

#[test]
fn a_wrong_installation_is_an_error_and_not_no_elixir() {
    let dir = tempfile::tempdir().unwrap();
    let vars = installed(dir.path());
    for name in ["OPENSEAT_TEST_ERLANG", "OPENSEAT_TEST_MIX_HOME"] {
        let mut vars = vars.clone();
        vars.remove(name);
        assert!(look(&vars).unwrap_err().contains(name));
    }
    for name in vars.keys() {
        for value in ["elixir/bin/elixir", "/nowhere"] {
            let mut vars = vars.clone();
            vars.insert(name, value.into());
            assert!(look(&vars).unwrap_err().contains(name), "{name}={value}");
        }
    }
    std::fs::remove_file(dir.path().join("elixir/bin/mix")).unwrap();
    assert!(look(&vars).unwrap_err().contains("bin/mix"));
}
