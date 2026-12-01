//! The files in `packaging/` agree with the code. Nothing here installs or
//! starts anything; the unit files themselves have not been started
//! anywhere yet.

use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::HELPER_SOCKET;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn packaged(name: &str) -> String {
    let path = root().join("packaging").join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The value of `key=` lines in a unit file.
fn values<'a>(unit: &'a str, key: &str) -> Vec<&'a str> {
    unit.lines()
        .filter_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        .collect()
}

#[test]
fn the_packaged_example_configuration_is_the_one_the_types_crate_tests() {
    let source = std::fs::read_to_string(root().join("crates/openseat-types/hub.example.toml"))
        .expect("the example configuration of openseat-types");
    assert_eq!(
        packaged("hub.toml.example"),
        source,
        "copy crates/openseat-types/hub.example.toml to packaging/hub.toml.example"
    );
    HubConfig::parse(&source).expect("the example configuration is valid");
}

#[test]
fn the_helpers_socket_is_where_the_hub_looks_and_only_the_hubs_user_can_open_it() {
    let socket = packaged("openseat-helper.socket");
    assert_eq!(values(&socket, "ListenStream"), [HELPER_SOCKET]);
    assert_eq!(values(&socket, "SocketUser"), ["openseat"]);
    assert_eq!(values(&socket, "SocketMode"), ["0600"]);
}

#[test]
fn the_hub_runs_unprivileged_with_one_capability_and_the_helper_under_usr() {
    let hub = packaged("openseat-hub.service");
    assert_eq!(values(&hub, "User"), ["openseat"]);
    assert_eq!(
        values(&hub, "AmbientCapabilities"),
        ["CAP_NET_BIND_SERVICE"]
    );
    assert_eq!(
        values(&hub, "CapabilityBoundingSet"),
        ["CAP_NET_BIND_SERVICE"]
    );
    assert_eq!(values(&hub, "NoNewPrivileges"), ["yes"]);

    let helper = packaged("openseat-helper.service");
    assert_eq!(values(&helper, "User"), ["root"]);
    // An instance unit sees `/usr` and runs the helper's `launch` command.
    let command = values(&helper, "ExecStart")[0];
    assert!(command.starts_with("/usr/lib/openseat/openseat-helper "));
    // The helper opens no network socket.
    assert_eq!(values(&helper, "RestrictAddressFamilies"), ["AF_UNIX"]);
}

#[test]
fn the_helper_can_write_the_accounts_of_unit_users_and_the_name_service_can_read_them() {
    // Found on systemd 255: a unit does not start as an id without an
    // account. The helper writes accounts to this directory, so its own
    // unit must be allowed to, and the package must bring the module that
    // makes them visible.
    let userdb = openseat_helper::users::DEFAULT_USERDB_DIR;
    assert_eq!(userdb, "/run/userdb");
    let helper = packaged("openseat-helper.service");
    let writable = values(&helper, "ReadWritePaths").join(" ");
    for path in ["/var/lib/openseat", "/run/openseat", userdb] {
        assert!(
            writable.split_whitespace().any(|p| p == path),
            "the helper's unit cannot write {path}: {writable}"
        );
    }
    let tmpfiles = packaged("openseat.tmpfiles");
    assert!(
        tmpfiles
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(userdb)),
        "{userdb} is not created before the helper starts"
    );
    let control = packaged("deb/control");
    let depends = values_colon(&control, "Depends");
    assert!(
        depends.split(',').any(|d| d.trim() == "libnss-systemd"),
        "the package does not depend on libnss-systemd: {depends}"
    );
}

/// The value of a `Key: value` line of a control file.
fn values_colon<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
        .map(str::trim)
        .unwrap_or_else(|| panic!("no `{key}` line"))
}

#[test]
fn the_directories_have_the_owners_and_modes_of_the_specification() {
    let tmpfiles = packaged("openseat.tmpfiles");
    let line = |path: &str| -> Vec<&str> {
        tmpfiles
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .find(|parts| parts.get(1) == Some(&path))
            .unwrap_or_else(|| panic!("{path} is not in openseat.tmpfiles"))
    };
    for path in [
        "/etc/openseat/keys",
        "/var/lib/openseat",
        "/var/lib/openseat/bundles",
        "/var/lib/openseat/envs",
        "/var/lib/openseat/builds",
        "/var/lib/openseat/spaces",
        "/var/lib/openseat/logs/instances",
        "/var/lib/openseat/logs/builds",
        "/var/lib/openseat/logs/deployments",
    ] {
        assert_eq!(line(path)[2..4], ["0700", "openseat"], "{path}");
    }
    assert_eq!(line("/run/openseat/i")[3], "openseat");
    assert!(packaged("openseat.sysusers").contains("\nu     openseat "));
}

#[test]
fn the_notes_say_what_was_not_shown_and_that_it_is_not_fit_for_untrusted_code() {
    let readme = packaged("README.md");
    // Whatever is verified later, these stay until all of it is.
    for needed in [
        "not yet fit for untrusted code",
        "have not been installed, and none of them has been",
        "Not shown anywhere: resource limits",
        "Not a normally booted host",
        "its own hardening directives have never been in effect",
        "can listen on a",
    ] {
        assert!(readme.contains(needed), "the notes no longer say: {needed}");
    }
}
