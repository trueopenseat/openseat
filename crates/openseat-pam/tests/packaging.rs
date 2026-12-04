//! The files of `packaging/` for openseat-pam agree with the program and
//! with the design. Nothing here installs or starts anything; the host
//! tests (`tests/host_pam.rs`) start the units.
#![cfg(target_os = "linux")]

use openseat_pam::answer::Timing;
use openseat_pam::config::{Config, DEFAULT_CONFIG};
use openseat_pam::lock::LOCK_DIR;
use openseat_types::pam_protocol::{PAM_SOCKET, limits};
use std::path::PathBuf;
use std::time::Duration;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    let path = root().join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn packaged(name: &str) -> String {
    read(&format!("packaging/{name}"))
}

/// The values of `key=` lines in a unit file.
fn values<'a>(unit: &'a str, key: &str) -> Vec<&'a str> {
    unit.lines()
        .filter_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        .collect()
}

fn value<'a>(unit: &'a str, key: &str) -> &'a str {
    match values(unit, key)[..] {
        [one] => one,
        ref other => panic!("{key} is set {} times", other.len()),
    }
}

#[test]
fn the_socket_is_where_the_hub_looks_one_process_per_connection_at_most_sixteen() {
    let socket = packaged("openseat-pam.socket");
    assert_eq!(value(&socket, "ListenStream"), PAM_SOCKET);
    assert_eq!(value(&socket, "SocketUser"), "openseat");
    assert_eq!(value(&socket, "SocketMode"), "0600");
    assert_eq!(value(&socket, "Accept"), "yes");
    assert_eq!(
        value(&socket, "MaxConnections"),
        limits::MAX_CONNECTIONS.to_string()
    );
    // The directory comes from tmpfiles, for root and the group openseat.
    let directory = std::path::Path::new(PAM_SOCKET)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap();
    let tmpfiles = packaged("openseat.tmpfiles");
    let line: Vec<&str> = tmpfiles
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|parts| parts.get(1) == Some(&directory))
        .unwrap_or_else(|| panic!("{directory} is not in openseat.tmpfiles"));
    assert_eq!(line[2..5], ["0750", "root", "openseat"]);
    // The per-account locks, root's alone.
    let locks: Vec<&str> = tmpfiles
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|parts| parts.get(1) == Some(&LOCK_DIR))
        .unwrap_or_else(|| panic!("{LOCK_DIR} is not in openseat.tmpfiles"));
    assert_eq!(locks[0], "d");
    assert_eq!(locks[2..5], ["0700", "root", "root"]);
}

#[test]
fn the_service_runs_the_installed_program_with_its_restrictions() {
    let service = packaged("openseat-pam@.service");
    assert_eq!(
        value(&service, "ExecStart"),
        format!("/usr/lib/openseat/openseat-pam --config {DEFAULT_CONFIG}")
    );
    for (key, expected) in [
        ("StandardInput", "socket"),
        ("StandardOutput", "socket"),
        ("StandardError", "journal"),
        ("User", "root"),
        ("RuntimeMaxSec", "25s"),
        ("KillMode", "control-group"),
        ("LimitCORE", "0"),
        ("UMask", "0077"),
        ("NoNewPrivileges", "yes"),
        (
            "CapabilityBoundingSet",
            "CAP_DAC_READ_SEARCH CAP_AUDIT_WRITE",
        ),
        ("PrivateNetwork", "yes"),
        ("RestrictAddressFamilies", "AF_UNIX AF_NETLINK"),
        ("IPAddressDeny", "any"),
        ("ProtectSystem", "strict"),
        ("ProtectHome", "yes"),
        ("PrivateTmp", "yes"),
        ("PrivateDevices", "yes"),
        ("ProtectProc", "invisible"),
        ("MemoryDenyWriteExecute", "yes"),
        ("SystemCallFilter", "@system-service"),
        ("TemporaryFileSystem", "/run:ro"),
        ("ProcSubset", "pid"),
        ("TasksMax", "16"),
        ("MemoryMax", "256M"),
        ("MemorySwapMax", "0"),
    ] {
        assert_eq!(value(&service, key), expected, "{key}");
    }
    // Nothing is writable but the directory of locks, and what the
    // include variant's drop-in binds.
    assert!(values(&service, "ReadWritePaths").is_empty());
    assert_eq!(values(&service, "BindPaths"), [LOCK_DIR]);
    // Of /run, only the journal, systemd's account look-up if it exists,
    // and the locks; not the socket's directory, nor anything else.
    let shown: Vec<&str> = values(&service, "BindReadOnlyPaths")
        .iter()
        .flat_map(|v| v.split_whitespace())
        .collect();
    assert_eq!(shown, ["/run/systemd/journal", "-/run/systemd/userdb"]);
    let hidden: Vec<&str> = values(&service, "InaccessiblePaths")
        .iter()
        .flat_map(|v| v.split_whitespace())
        .collect();
    for path in ["-/etc/openseat/keys", "-/var/lib/openseat", "-/root"] {
        assert!(hidden.contains(&path), "{path} is not hidden: {hidden:?}");
    }
    // No environment is given to the program.
    assert!(values(&service, "Environment").is_empty());
    assert!(values(&service, "EnvironmentFile").is_empty());
    // The unit's limit comes after the program's watchdog, which comes
    // after every answer.
    let timing = Timing::default();
    let watchdog = timing.watchdog.unwrap();
    assert!(watchdog < Duration::from_secs(25));
    assert!(timing.refusal + timing.write < watchdog);
}

#[test]
fn the_include_drop_in_is_inert_as_shipped() {
    let drop_in = packaged("openseat-pam-include.conf");
    for line in drop_in.lines().filter(|l| !l.trim().is_empty()) {
        assert!(line.starts_with('#'), "an active line: {line}");
    }
    // /run is a read-only tmpfs: paths there must be bound in.
    assert!(drop_in.contains("#BindPaths=-/run/faillock"));
    assert!(!drop_in.contains("ReadWritePaths=-/run"));
    assert!(drop_in.contains("#BindReadOnlyPaths=-/var/lib/sss/pipes -/var/lib/sss/mc"));
    assert!(drop_in.contains("Not tried."));
}

#[test]
fn the_pam_service_file_is_pam_unix_alone_without_nullok_or_a_lock_out() {
    let file = packaged("pam.d/openseat");
    let active: Vec<Vec<&str>> = file
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(
        active,
        [
            ["auth", "required", "pam_unix.so"],
            ["account", "required", "pam_unix.so"]
        ]
    );
}

#[test]
fn the_example_configuration_is_the_default_and_every_key_in_it_is_valid() {
    let example = packaged("pam.toml.example");
    assert_eq!(Config::parse(&example).unwrap(), Config::default());
    // With every key's line made active, as an operator would.
    let active: String = example
        .lines()
        .map(|l| match l.strip_prefix('#') {
            Some(rest) if rest.contains(" = ") && !rest.starts_with(' ') => rest,
            _ => l,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let config = Config::parse(&active).unwrap();
    assert_eq!(config.allowed_groups, ["analysts"]);
    assert_eq!(config.min_uid, 1000);
    assert!(!config.allow_admin_accounts);
    assert!(example.contains("#allow_admin_accounts = false"));
}

#[test]
fn the_package_ships_the_files_and_does_not_enable_the_socket() {
    let conffiles = packaged("deb/conffiles");
    assert!(conffiles.lines().any(|l| l == "/etc/pam.d/openseat"));
    let control = packaged("deb/control");
    let depends = control
        .lines()
        .find_map(|l| l.strip_prefix("Depends:"))
        .unwrap();
    assert!(
        depends.split(',').any(|d| d.trim() == "libpam0g"),
        "{depends}"
    );
    let postinst = packaged("deb/postinst");
    assert!(
        !postinst
            .lines()
            .any(|l| l.contains("enable") && l.contains("openseat-pam")),
        "postinst enables openseat-pam"
    );
    assert!(postinst.contains(
        "install -o root -g root -m 0644 \\\n            /usr/share/openseat/pam.toml.example /etc/openseat/pam.toml"
    ));
    let prerm = packaged("deb/prerm");
    let removal = prerm.split("upgrade | failed-upgrade) ;;").next().unwrap();
    assert!(removal.contains("systemctl disable --now openseat-pam.socket"));
    let build = read("scripts/build-release.sh");
    for (source, installed) in [
        ("\"$bin/openseat-pam\"", "usr/lib/openseat/openseat-pam"),
        (
            "packaging/openseat-pam.socket",
            "usr/lib/systemd/system/openseat-pam.socket",
        ),
        (
            "packaging/openseat-pam@.service",
            "usr/lib/systemd/system/openseat-pam@.service",
        ),
        ("packaging/pam.d/openseat", "etc/pam.d/openseat"),
        (
            "packaging/pam.toml.example",
            "usr/share/openseat/pam.toml.example",
        ),
        (
            "packaging/openseat-pam-include.conf",
            "usr/share/openseat/openseat-pam-include.conf",
        ),
    ] {
        assert!(
            build.contains(&format!("{source} {installed}")),
            "build-release.sh does not put {source} at {installed}"
        );
    }
}
