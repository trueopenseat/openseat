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
    // The socket's directory comes from tmpfiles, for root and the group
    // `openseat`. Left to the socket unit it is root:root, and the Hub's
    // user cannot enter it: found by tests/e2e/install.sh.
    let directory = std::path::Path::new(HELPER_SOCKET)
        .parent()
        .and_then(|p| p.to_str())
        .expect("the socket has a directory");
    let tmpfiles = packaged("openseat.tmpfiles");
    let line: Vec<&str> = tmpfiles
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|parts| parts.get(1) == Some(&directory))
        .unwrap_or_else(|| panic!("{directory} is not in openseat.tmpfiles"));
    assert_eq!(line[2..5], ["0750", "root", "openseat"]);
}

#[test]
fn removing_the_package_stops_every_kind_of_unit_the_helper_starts() {
    // Instances, builds, probes, runs, and the network units of instances,
    // which nothing else stops once the helper is gone.
    let prerm = packaged("deb/prerm");
    for kind in ["i", "b", "p", "r", "n", "v"] {
        assert!(
            prerm.contains(&format!("'openseat-{kind}-*.service'")),
            "prerm does not stop openseat-{kind}-* units"
        );
    }
}

/// The accounts of unit users and the groups of volumes go with the
/// package, each with its link by number, and nothing else does. The loops
/// of `prerm` are run here on a directory of the test.
#[test]
fn removing_the_package_removes_the_records_of_accounts_and_volumes() {
    let prerm = packaged("deb/prerm");
    let loops: String = prerm
        .split_inclusive("        done\n")
        .filter_map(|part| part.find("for record in").map(|at| &part[at..]))
        .collect();
    assert_eq!(loops.matches("for record in").count(), 2, "{loops}");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let kept = [
        "70001.group",
        "70002.group",
        "openseat-ns-t-v70001.group",
        "other.user",
    ];
    for name in [
        "openseat-u61184.user",
        "openseat-u61184.group",
        "openseat-v70000.group",
        "openseat-v70002.group",
        "openseat-ns-t-v70001.group",
        "other.user",
    ] {
        std::fs::write(path.join(name), "{}").unwrap();
    }
    for (link, to) in [
        ("61184.user", "openseat-u61184.user"),
        ("61184.group", "openseat-u61184.group"),
        ("70000.group", "openseat-v70000.group"),
        ("70001.group", "openseat-ns-t-v70001.group"),
        // The number is another's.
        ("70002.group", "other.user"),
    ] {
        std::os::unix::fs::symlink(to, path.join(link)).unwrap();
    }
    let script = loops.replace("/run/userdb", path.to_str().unwrap());
    let status = std::process::Command::new("/bin/sh")
        .args(["-e", "-c", &script])
        .status()
        .unwrap();
    assert!(status.success());
    let mut left: Vec<String> = std::fs::read_dir(path)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, kept);
}

/// What an enforced quota needs comes with the package where it can.
#[test]
fn the_package_recommends_the_quota_programs() {
    let control = packaged("deb/control");
    let line = control
        .lines()
        .find_map(|l| l.strip_prefix("Recommends: "))
        .unwrap();
    assert!(line.split(", ").any(|p| p == "quota"), "{line}");
    assert!(line.split(", ").any(|p| p == "acl"), "{line}");
}

/// `lsattr`: on ext4 and XFS nothing starts with a volume, of whatever
/// quota, before the helper has read whether its quota is a hard one.
#[test]
fn the_package_depends_on_what_every_volume_needs() {
    let control = packaged("deb/control");
    let line = control
        .lines()
        .find_map(|l| l.strip_prefix("Depends: "))
        .unwrap();
    assert!(line.split(", ").any(|p| p == "e2fsprogs"), "{line}");
}

#[test]
fn an_upgrade_restarts_the_helper_and_the_hub_in_that_order_and_stops_only_the_old_helper() {
    // What tests/e2e/upgrade.sh sees on a host, as far as the files say it.
    // The old package's `prerm upgrade` does nothing: instances keep running.
    let prerm = packaged("deb/prerm");
    let upgrade = prerm
        .lines()
        .find(|line| line.starts_with("upgrade"))
        .expect("prerm has a branch for an upgrade");
    assert_eq!(upgrade.trim(), "upgrade | failed-upgrade) ;;");
    // The new package's postinst stops the old helper (socket-activated, it
    // would keep serving), restarts its socket, then the Hub; and
    // openseat-pam's socket where the operator enabled it. It stops no other
    // unit.
    let postinst = packaged("deb/postinst");
    let actions: Vec<&str> = postinst
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("systemctl") && (line.contains("restart") || line.contains(" stop "))
        })
        .collect();
    assert_eq!(
        actions,
        [
            "systemctl stop openseat-helper.service || true",
            "systemctl restart openseat-helper.socket ||",
            "systemctl try-restart openseat-hub.service",
            "systemctl restart openseat-pam.socket ||"
        ]
    );
    for script in [&prerm, &postinst] {
        let before_removal = script.split("remove | deconfigure)").next().unwrap();
        assert!(
            !before_removal.contains("openseat-i-") && !before_removal.contains("openseat-n-"),
            "an upgrade must not touch the units of instances"
        );
    }
    // Both are restarted in one transaction; the order makes the new Hub
    // start against the new helper.
    let after = values(&packaged("openseat-hub.service"), "After").join(" ");
    assert!(
        after
            .split_whitespace()
            .any(|unit| unit == "openseat-helper.service"),
        "{after}"
    );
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
    // The helper's only network is TCP on the loopback address: its
    // probe holds a listener there that no unit may reach, and connects
    // to the ports probe units bind.
    assert_eq!(
        values(&helper, "RestrictAddressFamilies"),
        ["AF_UNIX AF_INET"]
    );
    assert_eq!(values(&helper, "IPAddressDeny"), ["any"]);
    assert_eq!(values(&helper, "IPAddressAllow"), ["localhost"]);
}

#[test]
fn the_package_brings_pasta_and_the_helper_can_write_the_namespace_directory() {
    // Every instance with network access gets a network namespace of its
    // own through pasta; without the package none can start.
    assert_eq!(openseat_helper::unit::PASTA, "/usr/bin/pasta");
    let control = packaged("deb/control");
    let depends = values_colon(&control, "Depends");
    for package in [openseat_helper::unit::PASTA_PACKAGE, "util-linux"] {
        assert!(
            depends.split(',').any(|d| d.trim() == package),
            "the package does not depend on {package}: {depends}"
        );
    }
    // Where the namespaces are bound: root's, made before the helper
    // starts with a read-only view of everything else, and not inside
    // the runtime directory, which is the Hub's.
    let netns = "/run/openseat-netns";
    let helper = packaged("openseat-helper.service");
    let writable = values(&helper, "ReadWritePaths").join(" ");
    assert!(
        writable.split_whitespace().any(|p| p == netns),
        "{writable}"
    );
    let tmpfiles = packaged("openseat.tmpfiles");
    let line: Vec<&str> = tmpfiles
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|parts| parts.get(1) == Some(&netns))
        .unwrap_or_else(|| panic!("{netns} is not in openseat.tmpfiles"));
    assert_eq!(line[2..5], ["0755", "root", "root"]);
    // The Hub makes a directory per build there for its proxy's socket.
    assert!(
        tmpfiles
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("/run/openseat/b"))
    );
}

#[test]
fn the_package_brings_the_apparmor_profile_the_network_units_ask_for() {
    use openseat_helper::unit::{PASTA_APPARMOR_FILE, PASTA_APPARMOR_PROFILE};
    // The profile pasta runs under: named as the network unit names it,
    // with the rules of pasta's own profile and the namespace directory.
    let profile = packaged("openseat-pasta.apparmor");
    assert!(
        profile.contains(&format!(
            "\nprofile {PASTA_APPARMOR_PROFILE} flags=(attach_disconnected) {{\n"
        )),
        "{profile}"
    );
    assert!(profile.contains("\n  include <abstractions/pasta>\n"));
    let rule = profile
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("/run/openseat"))
        .expect("a rule for the namespace directory");
    assert_eq!(
        rule.split_whitespace().collect::<Vec<_>>(),
        ["/run/openseat*-netns/{,*}", "r,"]
    );
    // Installed where AppArmor loads profiles at boot, kept as a
    // configuration file, and loaded at installation.
    let build = std::fs::read_to_string(root().join("scripts/build-release.sh")).unwrap();
    let target = PASTA_APPARMOR_FILE.trim_start_matches('/');
    assert!(
        build.contains(&format!(
            "put 0644 packaging/openseat-pasta.apparmor {target}\n"
        )),
        "scripts/build-release.sh does not install the profile"
    );
    assert!(build.contains("packaging/deb/conffiles \"$pkg/DEBIAN/conffiles\""));
    assert!(
        packaged("deb/conffiles")
            .lines()
            .any(|line| line == PASTA_APPARMOR_FILE)
    );
    let postinst = packaged("deb/postinst");
    assert!(
        postinst.contains(&format!("apparmor_parser -r -T -W {PASTA_APPARMOR_FILE}")),
        "{postinst}"
    );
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
        // The neutral form of a moving space (C78): the Hub's alone.
        "/var/lib/openseat/moving",
        // Volumes (GX-25): `systemd` in it is root's, made by the helper.
        "/var/lib/openseat/volumes",
        "/var/lib/openseat/logs/instances",
        "/var/lib/openseat/logs/builds",
        "/var/lib/openseat/logs/deployments",
    ] {
        assert_eq!(line(path)[2..4], ["0700", "openseat"], "{path}");
    }
    assert_eq!(line("/run/openseat/i")[3], "openseat");
    assert!(packaged("openseat.sysusers").contains("\nu     openseat "));
}

/// Volumes gave the helper's own unit no capability and no call: the two
/// things it may not do are done by the step's unit (GX-25, DL-16).
#[test]
fn the_helpers_unit_gained_nothing_for_volumes() {
    let unit = packaged("openseat-helper.service");
    for (key, value) in [
        (
            "CapabilityBoundingSet",
            "CAP_CHOWN CAP_FOWNER CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH",
        ),
        ("SystemCallFilter", "@system-service"),
        ("RestrictSUIDSGID", "yes"),
        ("PrivateDevices", "yes"),
        ("ProtectSystem", "strict"),
        (
            "ReadWritePaths",
            "/var/lib/openseat /run/openseat /run/userdb /run/openseat-netns",
        ),
    ] {
        assert_eq!(values(&unit, key), [value], "{key}");
    }
    let notes = packaged("README.md");
    for needed in ["volume-step", "package `quota`", "storage.volumes_dir"] {
        assert!(notes.contains(needed), "{needed}");
    }
}

#[test]
fn the_notes_say_what_was_run_where_and_what_was_not_verified() {
    let readme = packaged("README.md");
    // What is true of the files and of the verification today. Each line
    // goes only when the thing it says was not done has been done.
    for needed in [
        "What a host provides is established on that host, by test",
        "NOT FIT FOR\nUNTRUSTED CODE ON THIS HOST",
        "The package installed with `apt-get` on a normally booted host",
        "rehearsed in the namespaced systemd only",
        "on a normally booted\n    host",
        "AppArmor",
        "IPv6",
        "Other distributions",
        "by a second person",
        "A 24-hour run",
        "one `pasta` process per instance",
    ] {
        assert!(readme.contains(needed), "the notes no longer say: {needed}");
    }
    // A blanket statement that nothing may run behind it is gone: the
    // statement is the probe's, per host.
    assert!(!readme.contains("Do\nnot put publishers' code behind it"));
}

#[test]
fn the_accounts_are_written_early_in_the_boot_before_any_dynamic_user_can_start() {
    // C121 (1): before sysinit.target, so before any service of the boot,
    // and without the default dependencies, which would order it after
    // sysinit.target.
    let unit = packaged("openseat-helper-accounts.service");
    assert_eq!(values(&unit, "DefaultDependencies"), ["no"]);
    assert_eq!(values(&unit, "Type"), ["oneshot"]);
    // Known after it ran: a later transaction that pulls sysinit.target
    // does not start it again beside the helper (C124(9)).
    assert_eq!(values(&unit, "RemainAfterExit"), ["yes"]);
    // It requires no mount and is ordered after the local file systems
    // only, so that a data directory on a network mount, which comes
    // after the network and so after sysinit.target, makes no ordering
    // cycle (C128(10)).
    let default_data = openseat_types::config::HubConfig::parse(&packaged("hub.toml.example"))
        .unwrap()
        .server
        .data_dir;
    // It runs when a directory that holds stored ids is not empty, not
    // on the data directory, which the package's tmpfiles.d fills with
    // empty directories (C130(5)).
    let data = default_data.to_str().unwrap();
    assert_eq!(
        values(&unit, "ConditionDirectoryNotEmpty"),
        ["spaces", "builds", "envs", "moving", "volumes/systemd"]
            .map(|dir| format!("|{data}/{dir}"))
    );
    let tmpfiles = packaged("openseat.tmpfiles");
    for dir in ["spaces", "builds", "envs", "moving", "volumes"] {
        assert!(
            tmpfiles.contains(&format!("{data}/{dir} ")),
            "{dir} is not made by tmpfiles.d"
        );
    }
    // It claims no ordering it does not have.
    assert!(!unit.contains("after the data directory's mount"));
    for pulls in [
        "RequiresMountsFor",
        "WantsMountsFor",
        "Requires",
        "Wants",
        "BindsTo",
        "Requisite",
    ] {
        assert!(values(&unit, pulls).is_empty(), "{pulls}");
    }
    assert_eq!(values(&unit, "User"), ["root"]);
    let before = values(&unit, "Before").join(" ");
    for needed in ["sysinit.target", "shutdown.target"] {
        assert!(before.split_whitespace().any(|u| u == needed), "{before}");
    }
    let after = values(&unit, "After").join(" ");
    let mut after: Vec<&str> = after.split_whitespace().collect();
    after.sort_unstable();
    assert_eq!(
        after,
        [
            "local-fs.target",
            "systemd-sysusers.service",
            "systemd-tmpfiles-setup.service"
        ]
    );
    // The start has a time limit; the lock is waited for 10 seconds.
    let limit: u64 = values(&unit, "TimeoutStartSec")
        .first()
        .and_then(|v| v.parse().ok())
        .expect("TimeoutStartSec= in seconds");
    assert!((30..=300).contains(&limit), "{limit}");
    assert_eq!(values(&unit, "WantedBy"), ["sysinit.target"]);
    assert_eq!(
        values(&unit, "ExecStart"),
        ["/usr/lib/openseat/openseat-helper restore-accounts --config /etc/openseat/hub.toml"]
    );
    // The package installs it and enables it, and removing it disables it.
    let release = std::fs::read_to_string(root().join("scripts/build-release.sh")).unwrap();
    assert!(release.contains(
        "put 0644 packaging/openseat-helper-accounts.service usr/lib/systemd/system/openseat-helper-accounts.service"
    ));
    assert!(
        packaged("deb/postinst")
            .lines()
            .any(|l| l.trim().starts_with("systemctl enable")
                && l.contains("openseat-helper-accounts.service"))
    );
    assert!(
        packaged("deb/prerm")
            .lines()
            .any(|l| l.trim().starts_with("systemctl disable")
                && l.contains("openseat-helper-accounts.service"))
    );
}

/// C134(1): the Hub's unit as packaged lets it write the podman kind's two
/// roots and keeps a source of liveness the kind can read (the control
/// group tree, readable under `ProtectControlGroups=yes`; signal 0, which
/// no setting of the unit hides).
#[test]
fn the_hub_unit_gives_the_podman_kind_its_roots_and_a_source_of_liveness() {
    let hub = packaged("openseat-hub.service");
    let writable = values(&hub, "ReadWritePaths").join(" ");
    for root in [
        openseat_types::podman::RUN_ROOT,
        openseat_types::podman::DATA_ROOT,
    ] {
        let optional = format!("-{root}");
        assert!(
            writable.split_whitespace().any(|p| p == optional),
            "{root} is not writable for the Hub: {writable}"
        );
    }
    // A private PID namespace would hide every process and make signal 0
    // answer "no such process" for each; the kind would refuse to start.
    assert!(values(&hub, "PrivatePIDs").iter().all(|v| *v != "yes"));
    assert_ne!(values(&hub, "ProtectControlGroups"), ["private"]);
}

/// GX-29: the kernel keeps a process from the others of its user only when
/// that user may not read its program. The helper's program is the first
/// of every unit, so the package makes it readable by root alone, and
/// nothing of the package changes that afterwards.
#[test]
fn only_root_may_read_the_first_program_of_the_units() {
    let release = std::fs::read_to_string(root().join("scripts/build-release.sh")).unwrap();
    let lines: Vec<&str> = release
        .lines()
        .filter(|line| line.starts_with("put ") && line.contains("/openseat-helper\""))
        .collect();
    assert_eq!(
        lines,
        ["put 0711 \"$bin/openseat-helper\" usr/lib/openseat/openseat-helper"]
    );
    // Root's, whoever builds the package.
    assert!(release.contains("dpkg-deb --root-owner-group"));
    for script in ["postinst", "prerm", "postrm"] {
        let text = packaged(&format!("deb/{script}"));
        assert!(!text.contains("chmod"), "{script} changes a mode");
    }
    assert!(
        packaged("README.md").contains("`/usr/lib/openseat/openseat-helper`, root's, mode 0711")
    );
}

/// systemd answers `openat2` with ENOSYS in every unit with
/// `RestrictSUIDSGID=yes`, which each packaged service has. So no code may
/// need it. The files listed ask for it first and have another way, which
/// their tests run; a new one uses `openseat_shim::beneath` instead.
#[test]
fn no_code_needs_the_call_that_the_packaged_units_refuse() {
    for unit in [
        "openseat-hub.service",
        "openseat-helper.service",
        "openseat-helper-accounts.service",
        "openseat-pam@.service",
    ] {
        assert_eq!(
            values(&packaged(unit), "RestrictSUIDSGID"),
            ["yes"],
            "{unit}"
        );
    }
    let mut found = Vec::new();
    let mut dirs: Vec<_> = std::fs::read_dir(root().join("crates"))
        .unwrap()
        .map(|krate| krate.unwrap().path().join("src"))
        .collect();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                let calls = |line: &str| {
                    let code = line.split("//").next().unwrap_or_default();
                    // Not `without_openat2`, the tests' name for its absence.
                    code.contains("SYS_openat2")
                        || code
                            .match_indices("openat2")
                            .any(|(at, _)| !code[..at].ends_with('_'))
                };
                if text.lines().any(calls) {
                    let path = path.strip_prefix(root().join("crates")).unwrap();
                    found.push(path.display().to_string());
                }
            }
        }
    }
    found.sort();
    assert_eq!(
        found,
        [
            "openseat-exec/src/podman/transfer.rs",
            "openseat-shim/src/probe.rs",
        ]
    );
}
