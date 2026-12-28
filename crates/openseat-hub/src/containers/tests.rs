//! Tests of the printed scripts. They run `bash`: the syntax of each
//! script, the subordinate range rule on files of the test's, and the
//! set-up and the undo with every command that touches the host replaced
//! by a function that writes down what it would make or remove.

use super::*;
use openseat_types::podman::{DEFAULT_RUNTIME_USER, DEFAULT_SOCKET};
use std::collections::BTreeSet;
use std::process::Command;

fn addresses() -> Vec<IpAddr> {
    [
        "127.0.0.1",
        "192.0.2.10",
        "198.51.100.7",
        "169.254.77.1",
        "::1",
        "2001:db8::5",
        "fe80::1",
    ]
    .iter()
    .map(|a| a.parse().unwrap())
    .collect()
}

fn setup() -> String {
    setup_script(&Settings::default(), (61184, 65519), &addresses()).unwrap()
}

fn undo() -> String {
    undo_script(&Settings::default()).unwrap()
}

fn rules() -> String {
    network_rules_script(&Settings::default(), &addresses()).unwrap()
}

fn recover() -> String {
    recover_script(DEFAULT_RUNTIME_USER, 990).unwrap()
}

fn bash(args: &[&str], dir: &Path) -> (bool, String) {
    let out = Command::new("bash")
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("bash runs");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The script without its last line, `main "$@"`, to be sourced.
fn body(script: &str) -> String {
    let trimmed = script.trim_end();
    let body = trimmed
        .strip_suffix("main \"$@\"")
        .expect("every script ends with main \"$@\"");
    body.to_owned()
}

#[test]
fn bash_accepts_the_four_scripts() {
    let dir = tempfile::tempdir().unwrap();
    for (name, script) in [
        ("setup", setup()),
        ("undo", undo()),
        ("rules", rules()),
        ("recover", recover()),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, &script).unwrap();
        let (ok, out) = bash(&["-n", path.to_str().unwrap()], dir.path());
        assert!(ok, "{name}: {out}");
    }
}

/// C98, as it is to be amended (L1, E13): standard input from /dev/null,
/// both outputs through a pipe of printable text, and the API service's
/// configuration.
#[test]
fn the_recovery_is_c98s_text_exactly() {
    assert_eq!(
        recover(),
        "systemd-run --quiet --wait --pipe --collect --uid=openseat-runtime \
         -p IPAddressDeny=any -p RuntimeMaxSec=600 \
         -p Environment=XDG_RUNTIME_DIR=/run/user/990 \
         -p Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/990/bus \
         -p Environment=CONTAINERS_CONF=/etc/openseat/podman-containers.conf \
         -p WorkingDirectory=/ /usr/bin/podman \
         --default-mounts-file=/etc/openseat/podman-mounts.conf system migrate \
         </dev/null 2>&1 | tr -cd '[:print:]\\n'\n"
    );
    // Run as root would run it, with systemd-run replaced: no descriptor
    // of the caller's but /dev/null and the pipe reaches the command, and
    // its escape sequences do not reach the caller.
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("systemd-run");
    std::fs::write(
        &fake,
        "#!/bin/sh\nfor fd in 0 1 2; do readlink /proc/$$/fd/$fd; done\nprintf 'x\\033[2Jy\\n' >&2\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new("bash")
        .args(["-c", &format!("PATH=$PWD:$PATH; {}", recover())])
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text:?}");
    assert_eq!(lines[0], "/dev/null", "{text:?}");
    assert!(
        lines[1].starts_with("pipe:") && lines[2] == lines[1],
        "{text:?}"
    );
    assert_eq!(lines[3], "x[2Jy", "{text:?}");
    assert!(recover_script("openseat-runtime", 0).is_err());
    assert!(recover_script("x; reboot", 990).is_err());
    assert_eq!(
        uid_in_passwd(
            "root:x:0:0::/root:/bin/bash\nopenseat-runtime:x:990:990::/var/lib/openseat-runtime:/usr/sbin/nologin\n",
            "openseat-runtime"
        ),
        Some(990)
    );
    assert_eq!(
        uid_in_passwd("openseat-runtimex:x:5:5::/:/bin/sh\n", "openseat-runtime"),
        None
    );
    // Only digits are a user id (L10).
    for odd in ["+990", "-1", "", "99a", " 990"] {
        let passwd = format!("openseat-runtime:x:{odd}:990::/:/usr/sbin/nologin\n");
        assert_eq!(uid_in_passwd(&passwd, "openseat-runtime"), None, "{odd:?}");
    }
}

/// Each step of §2's table, by what does it, is in the set-up once.
#[test]
fn each_step_of_the_table_is_in_the_setup_once() {
    let script = setup();
    for step in [
        "groupadd --system",
        "useradd --system",
        "usermod --add-subuids",
        "loginctl enable-linger",
        "Delegate=cpu memory pids",
        "IPAddressDeny=$ADDRESS_DENY",
        "ListenStream=$SOCKET",
        "SocketMode=0666",
        "systemd-tmpfiles --create",
        "user_manager unset-environment",
        "write_file \"$SETUP_FILE\"",
        "base_hosts_file = \"none\"",
        "\nEnvironment=CONTAINERS_CONF=$CONTAINERS_CONF\n",
        "write_file \"$CONTAINERS_CONF\" 0644",
        "write_file \"$MOUNTS_FILE\" 0644",
        "hooks_dir = []",
        "http_proxy = false",
        "annotations = [\"$CONF_CANARY_KEY=$CONF_CANARY_VALUE\"]",
        "ExecStart=$PODMAN_SERVICE",
        "deny_job cron /usr/bin/crontab /etc/cron.allow /etc/cron.deny",
        "deny_job at /usr/bin/at /etc/at.allow /etc/at.deny",
        "RequiresMountsFor=$RUN_ROOT",
        "  check_allow_lists \"$uid\"\n",
        "Where=$RUN_ROOT",
        "systemctl enable --now -- \"$RUN_ROOT_UNIT\"",
        "  check_socket_dir\n",
        "install -d -m 0700 -o \"$RUNTIME_USER\" -g \"$RUNTIME_GROUP\" -- \"./$VOLUMES_BACKEND\"",
    ] {
        assert_eq!(script.matches(step).count(), 1, "{step}");
    }
    let main = script.split("\nmain() {").nth(1).unwrap();
    for call in [
        "check_run_root",
        "check_volumes_dir",
        "step_user",
        "step_jobs",
        "step_subids",
        "step_delegate",
        "step_network",
        "step_run_root",
        "step_trees",
        "step_linger",
        "step_environment",
        "step_containers_conf",
        "step_socket",
        "step_volumes",
        "step_record",
    ] {
        assert_eq!(main.matches(&format!("  {call}\n")).count(), 1, "{call}");
    }
    // No group for the socket (A7), and the user not in the Hub's group.
    assert!(!script.contains("SocketGroup"));
    // The runtime root is checked before anything is installed (E4), and
    // the tmpfs is mounted before the directories are made in it.
    let order: Vec<usize> = ["  check_run_root\n", "  step_user\n"]
        .iter()
        .map(|c| main.find(c).unwrap())
        .collect();
    assert!(order[0] < order[1]);
    let order: Vec<usize> = ["  step_run_root\n", "  step_trees\n"]
        .iter()
        .map(|c| main.find(c).unwrap())
        .collect();
    assert!(order[0] < order[1]);
    assert!(script.contains(&format!("PODMAN_SERVICE='/usr/bin/podman --log-level=info --default-mounts-file={MOUNTS_FILE} system service'")));
    assert!(
        script.contains(
            "RUN_ROOT_OPTIONS='mode=0710,nosuid,nodev,noexec,size=512m,nr_inodes=1048576'"
        )
    );
    assert!(script.contains(
        "RUN_ROOT_QUOTA='usrquota,usrquota_block_hardlimit=96m,usrquota_inode_hardlimit=196608'"
    ));
    assert!(script.contains("CONF_CANARY_KEY='io.openseat.containers-conf'"));
    assert!(script.contains(
        "RUN_ROOT_QUOTA_PROBE='usrquota,usrquota_block_hardlimit=1m,usrquota_inode_hardlimit=64'"
    ));
}

/// E12: the configuration file as the set-up writes it, read as TOML:
/// each key in the table where Podman reads it.
#[test]
fn the_configuration_file_sets_each_key_in_its_table() {
    let script = setup();
    let text = script
        .split("write_file \"$CONTAINERS_CONF\" 0644 <<EOF\n")
        .nth(1)
        .and_then(|rest| rest.split("\nEOF\n").next())
        .unwrap()
        .replace("$SETUP_MARK", SETUP_MARK)
        .replace("$CONF_CANARY_KEY", CONF_CANARY_KEY)
        .replace("$CONF_CANARY_VALUE", CONF_CANARY_VALUE);
    assert!(!text.contains('$'), "{text}");
    let conf: toml::Table = toml::from_str(&text).unwrap();
    let table = |name: &str| conf[name].as_table().unwrap().clone();
    let containers = table("containers");
    let engine = table("engine");
    assert_eq!(
        engine["hooks_dir"],
        toml::Value::Array(vec![]),
        "hooks_dir is an [engine] key"
    );
    assert_eq!(containers["http_proxy"], toml::Value::Boolean(false));
    assert_eq!(
        containers["base_hosts_file"],
        toml::Value::String("none".to_owned())
    );
    assert_eq!(
        containers["annotations"],
        toml::Value::Array(vec![toml::Value::String(format!(
            "{CONF_CANARY_KEY}={CONF_CANARY_VALUE}"
        ))])
    );
    assert_eq!(conf.len(), 2, "{conf:?}");
    assert_eq!(containers.len(), 4, "{containers:?}");
    assert_eq!(engine.len(), 1, "{engine:?}");
}

#[test]
fn the_tmpfiles_file_has_exactly_the_lines_of_tree_modes() {
    let script = setup();
    let lines: Vec<&str> = script.lines().filter(|l| l.starts_with("d /")).collect();
    let expected = [
        "d /run/openseat-podman 0750 openseat-runtime openseat -",
        "d /var/lib/openseat-podman 0711 root root -",
        "d /var/lib/openseat-podman/data 0700 openseat-runtime openseat-runtime -",
        "d /var/lib/openseat-podman/transfer 3730 openseat openseat-runtime -",
        "d /var/lib/openseat-podman/logs 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr/i 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr/h 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr/b 0710 openseat openseat-runtime -",
    ];
    assert_eq!(lines, expected);
    assert!(script.contains(
        "check_tree '/var/lib/openseat-podman/transfer' 'openseat' 'openseat-runtime' '3730'"
    ));
}

/// Z1's first half: the set-up names no path the package makes, but its
/// record and Podman's one configuration file in /etc/openseat, which are
/// new files there (C70, C113).
#[test]
fn the_setup_names_no_path_of_the_package() {
    let tmpfiles = include_str!("../../../../packaging/openseat.tmpfiles");
    let package: Vec<&str> = tmpfiles
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| l.split_whitespace().nth(1))
        .collect();
    assert!(package.contains(&"/run/openseat"), "{package:?}");
    for script in [setup(), undo(), rules()] {
        // The package's directories the scripts refuse to take.
        let script = script
            .replace(
                "/run/openseat-helper | /run/openseat-pam | /run/openseat-netns",
                "<the package's directories>",
            )
            .replace(SETUP_FILE, "<the record>")
            .replace(CONTAINERS_CONF, "<the configuration>")
            .replace(MOUNTS_FILE, "<the mounts file>");
        for path in &package {
            for (at, _) in script.match_indices(path) {
                let next = script[at + path.len()..].chars().next();
                // `/run/openseat-podman` is not `/run/openseat`.
                assert!(
                    next.is_some_and(|c| c == '-' || c.is_ascii_alphanumeric()),
                    "a script names {path}"
                );
            }
        }
    }
}

#[test]
fn the_address_rules_hold_every_address_but_loopback() {
    let script = rules();
    assert!(script.contains(
        "ADDRESS_DENY='169.254.0.0/16 fe80::/10 fd00:ec2::254/128 fd00:ec2::23/128 \
         fd00:a9fe:a9fe::1/128 fd20:ce::254/128 \
         fd00:c1::a9fe:a9fe/128 100.100.100.200/32 168.63.129.16/32 \
         192.0.2.10/32 198.51.100.7/32 2001:db8::5/128'"
    ));
    assert!(script.contains("ADDRESS_ALLOW='169.254.1.1/32'"));
    assert!(script.contains("ADDRESS_COUNT='3'"));
    // The set-up holds the same step, with the same values.
    assert!(setup().contains(
        "ADDRESS_DENY='169.254.0.0/16 fe80::/10 fd00:ec2::254/128 fd00:ec2::23/128 \
         fd00:a9fe:a9fe::1/128 fd20:ce::254/128 \
         fd00:c1::a9fe:a9fe/128 100.100.100.200/32 168.63.129.16/32 192.0.2.10/32"
    ));
}

#[test]
fn the_hosts_addresses_are_read_from_proc() {
    let trie = "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 0.0.0.0\n        /0 universe UNICAST\n     \
                +-- 127.0.0.0/8 2 0 2\n        +-- 127.0.0.0/31 1 0 0\n           |-- 127.0.0.1\n              \
                /32 host LOCAL\n     |-- 192.0.2.10\n        /32 host LOCAL\n     |-- 192.0.2.255\n        \
                /32 link BROADCAST\nLocal:\n     |-- 192.0.2.10\n        /32 host LOCAL\n";
    let found: Vec<String> = parse_fib_trie(trie).iter().map(|a| a.to_string()).collect();
    assert_eq!(found, ["127.0.0.1", "192.0.2.10"]);
    let inet6 = "00000000000000000000000000000001 01 80 10 80       lo\n\
                 20010db8000000000000000000000005 02 40 00 80     eth0\n\
                 fe800000000000000000000000000001 02 40 20 80     eth0\n";
    let found: Vec<String> = parse_if_inet6(inet6)
        .iter()
        .map(|a| a.to_string())
        .collect();
    assert_eq!(found, ["::1", "2001:db8::5", "fe80::1"]);
    // This machine's own: at least loopback.
    assert!(host_addresses().unwrap().iter().any(|a| a.is_loopback()));
    // L2: only a missing if_inet6 means no IPv6; a fib_trie without
    // 127.0.0.1 is not read.
    use std::io::{Error, ErrorKind};
    let missing = || Err(Error::from(ErrorKind::NotFound));
    let all = addresses_from(Ok(trie.to_owned()), missing()).unwrap();
    assert_eq!(all.len(), 2);
    let denied = addresses_from(
        Ok(trie.to_owned()),
        Err(Error::from(ErrorKind::PermissionDenied)),
    );
    assert!(denied.unwrap_err().contains("if_inet6"));
    let unknown = addresses_from(Ok("a format of another kernel\n".to_owned()), missing());
    assert!(unknown.unwrap_err().contains("127.0.0.1"));
    assert!(addresses_from(missing(), Ok(inet6.to_owned())).is_err());
}

#[test]
fn hostile_values_are_refused() {
    let with = |user: &str, socket: &str| Settings {
        socket: PathBuf::from(socket),
        runtime_user: user.to_owned(),
        accept_version: None,
        ..Settings::default()
    };
    for user in [
        "a'b",
        "x;rm -rf /",
        "$(id)",
        "`id`",
        "root",
        "openseat",
        "-o",
        "",
        "Runtime",
        "a b",
        "a\nb",
        "rünt",
        "abcdefghijklmnopqrstuvwxyzabcdefg",
        "nobody",
    ] {
        let s = with(user, DEFAULT_SOCKET);
        assert!(setup_script(&s, (61184, 65519), &[]).is_err(), "{user:?}");
        assert!(undo_script(&s).is_err(), "{user:?}");
        assert!(network_rules_script(&s, &[]).is_err(), "{user:?}");
        assert!(recover_script(user, 990).is_err(), "{user:?}");
    }
    for socket in [
        "relative/podman.sock",
        "/run/x y/podman.sock",
        "/run/x'y/podman.sock",
        "/run/../etc/podman.sock",
        "/run/./x/podman.sock",
        "/run//x/podman.sock",
        "/run/x/podman.sock/",
        "/run/podman.sock",
        "/run/a/b/podman.sock",
        "/tmp/x/podman.sock",
        "/run/openseat/podman.sock",
        "/run/openseat-helper/podman.sock",
        "/run/openseat-ctr/podman.sock",
        "/run/user/podman.sock",
        "/run/x\n/podman.sock",
        "/run/$(id)/podman.sock",
        // System directories: the set-up would give them to the runtime
        // user, and the undo remove them (C115(3)).
        "/run/dbus/podman.sock",
        "/run/lock/podman.sock",
        "/run/sshd/podman.sock",
        "/run/-x/podman.sock",
        "/run/podman/podman.sock",
        "/run/containers/podman.sock",
        "/run/openseat-/podman.sock",
        "/run/openseatx/podman.sock",
        "/run/openseat-netns/podman.sock",
        "/run/openseat-pam/podman.sock",
    ] {
        let s = with(DEFAULT_RUNTIME_USER, socket);
        assert!(setup_script(&s, (61184, 65519), &[]).is_err(), "{socket:?}");
        assert!(undo_script(&s).is_err(), "{socket:?}");
    }
    let mut s = Settings::default();
    for version in [
        "4.9.3;id", "4.9.3 x", "", "$(id)", "5.4'", "-5.4", "--help", "x5",
    ] {
        s.accept_version = Some(version.to_owned());
        assert!(
            setup_script(&s, (61184, 65519), &[]).is_err(),
            "{version:?}"
        );
    }
    s.accept_version = Some("5.4.0".to_owned());
    assert!(
        setup_script(&s, (61184, 65519), &[])
            .unwrap()
            .contains("ACCEPT_VERSION='5.4.0'")
    );
    for range in [(0, 10), (10, 9)] {
        assert!(
            setup_script(&Settings::default(), range, &[]).is_err(),
            "{range:?}"
        );
    }
    // A plain other name and socket are taken, quoted.
    let s = with("podrun_2", "/run/openseat-podrun/api.sock");
    let script = setup_script(&s, (61184, 65519), &[]).unwrap();
    assert!(script.contains("RUNTIME_USER='podrun_2'"));
    assert!(script.contains("d /run/openseat-podrun 0750 podrun_2 openseat -"));
    assert_eq!(quote("a'b"), r"'a'\''b'");
}

#[test]
fn the_hubs_directories_and_the_kinds_are_apart() {
    let mut config = HubConfig::default();
    assert!(check_apart(&Settings::default(), &config).is_ok());
    for bad in [
        "/var/lib/openseat-podman/hub",
        "/var/lib",
        "/",
        "/run/openseat-ctr",
    ] {
        config.server.data_dir = PathBuf::from(bad);
        assert!(check_apart(&Settings::default(), &config).is_err(), "{bad}");
    }
    // L8: `..` is refused, and a link is followed.
    config.server.data_dir = PathBuf::from("/var/lib/x/../openseat-podman");
    assert!(check_apart(&Settings::default(), &config).is_err());
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::os::unix::fs::symlink(&tree, dir.path().join("link")).unwrap();
    let hub = dir.path().join("link").join("hub");
    assert!(paths_apart(&[hub.as_path()], &[tree.as_path()]).is_err());
    let elsewhere = dir.path().join("elsewhere");
    assert!(paths_apart(&[elsewhere.as_path()], &[tree.as_path()]).is_ok());
}

/// Runs `choose_subids` of the set-up on the files given.
fn choose(subuid: &str, subgid: &str, ids: &str, helper: (u32, u32)) -> String {
    choose_with(&Settings::default(), subuid, subgid, ids, helper)
}

fn choose_with(
    settings: &Settings,
    subuid: &str,
    subgid: &str,
    ids: &str,
    helper: (u32, u32),
) -> String {
    let dir = tempfile::tempdir().unwrap();
    let script = setup_script(settings, helper, &[]).unwrap();
    std::fs::write(dir.path().join("body"), body(&script)).unwrap();
    std::fs::write(dir.path().join("subuid"), subuid).unwrap();
    std::fs::write(dir.path().join("subgid"), subgid).unwrap();
    std::fs::write(dir.path().join("ids"), ids).unwrap();
    let (ok, out) = bash(
        &["-c", ". ./body && choose_subids subuid subgid ids 990"],
        dir.path(),
    );
    assert!(ok, "{out}");
    out.trim().to_owned()
}

const HELPER: (u32, u32) = (61184, 65519);

#[test]
fn a_new_range_is_the_lowest_free_one() {
    assert_eq!(choose("", "", "0\n990\n", HELPER), "new 1000000");
    // Another user's range, the helper's ids and an id of the user
    // database are each stepped over.
    assert_eq!(
        choose("other:1000000:65536\n", "", "", HELPER),
        "new 1065536"
    );
    assert_eq!(choose("", "other:1065536:10\n", "", HELPER), "new 1000000");
    // A range that reaches into the first candidate by one id moves it.
    assert_eq!(choose("", "other:1065535:1\n", "", HELPER), "new 1065536");
    assert_eq!(choose("", "", "", (1000000, 1000010)), "new 1065536");
    assert_eq!(choose("", "", "1000500\n", HELPER), "new 1065536");
    assert_eq!(
        choose(
            "# a comment\n\nother:1000000:65536\nmore:1065536:1\n",
            "",
            "",
            HELPER
        ),
        "new 1131072"
    );
}

#[test]
fn the_users_own_range_is_kept_once_it_is_right() {
    let own = "openseat-runtime:1000000:65536\n";
    assert_eq!(choose(own, own, "", HELPER), "keep 1000000");
    let by_id = "990:1065536:65536\n";
    assert_eq!(choose(by_id, by_id, "", HELPER), "keep 1065536");
}

#[test]
fn a_wrong_range_of_the_user_is_refused() {
    let own = "openseat-runtime:1000000:65536\n";
    let refused = |answer: String, says: &str| {
        assert!(answer.starts_with("refuse "), "{answer}");
        assert!(answer.contains(says), "{answer}");
    };
    // Another size.
    let small = "openseat-runtime:1000000:1000\n";
    refused(choose(small, small, "", HELPER), "another size");
    // Two ranges, or one in a file only.
    let two = "openseat-runtime:1000000:65536\nopenseat-runtime:2000000:65536\n";
    refused(choose(two, two, "", HELPER), "2 ranges");
    refused(choose(own, "", "", HELPER), "exactly one of each");
    // Different starts.
    refused(
        choose(own, "openseat-runtime:1065536:65536\n", "", HELPER),
        "the same range",
    );
    // Overlapping another user's, the helper's ids, an id of the database.
    refused(
        choose(&format!("{own}other:1030000:65536\n"), own, "", HELPER),
        "the subordinate ids of other in /etc/subuid",
    );
    refused(
        choose(own, own, "", (1000000, 1000100)),
        "isolation.uid_range",
    );
    refused(choose(own, own, "1000005\n", HELPER), "the id 1000005");
    // A line that cannot be read.
    refused(choose("broken line\n", "", "", HELPER), "cannot read");
}

/// GX-66: the containers' ids on the host are never the groups that the
/// helper gives to volumes. Mutation caught: the comparison left out.
#[test]
fn the_subordinate_range_avoids_the_groups_of_volumes() {
    let choose = |subids: &str, groups| {
        let settings = Settings {
            helper_groups: groups,
            ..Settings::default()
        };
        choose_with(&settings, subids, subids, "", (61184, 65519))
    };
    assert_eq!(choose("", None), "new 1000000");
    assert_eq!(choose("", Some((70_000, 70_999))), "new 1000000");
    assert_eq!(choose("", Some((1_065_535, 1_065_600))), "new 1131072");
    let own = "openseat-runtime:1000000:65536\n";
    assert_eq!(choose(own, Some((1_065_536, 1_065_600))), "keep 1000000");
    let refused = choose(own, Some((1_065_535, 1_065_600)));
    assert!(
        refused.starts_with("refuse ") && refused.contains("isolation.volume_gids"),
        "{refused}"
    );
}

/// The set-up or the undo, sourced, with every command that would touch
/// the host replaced: it writes "made PATH" or "removed PATH" for each
/// file and directory it would make or remove.
fn simulate(script: &str) -> (BTreeSet<PathBuf>, BTreeSet<PathBuf>, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("body"), body(script)).unwrap();
    std::fs::write(dir.path().join("sub"), "").unwrap();
    let harness = r#"
set -eu
. ./body
LOG=$PWD/log
: >"$LOG"
need_root() { :; }
check_host() { :; }
getent() {
  case "$1 ${2-}" in
    "passwd openseat-runtime") echo "openseat-runtime:x:990:990::/var/lib/openseat-runtime:/usr/sbin/nologin" ;;
    "passwd openseat") echo "openseat:x:991:991::/var/lib/openseat:/usr/sbin/nologin" ;;
    "group openseat-runtime") echo "openseat-runtime:x:990:" ;;
    "group openseat") echo "openseat:x:991:" ;;
    "passwd ") printf 'root:x:0:0\nopenseat:x:991:991\nopenseat-runtime:x:990:990\n' ;;
    "group ") printf 'root:x:0:\n' ;;
    *) return 2 ;;
  esac
}
id() { echo openseat-runtime; }
groupadd() { echo "ran groupadd $*" >>"$LOG"; }
useradd() { echo "ran useradd $*" >>"$LOG"; }
install() { :; }
usermod() { echo "openseat-runtime:${2%-*}:65536" >>"$PWD/sub"; }
loginctl() { echo "ran loginctl $*" >>"$LOG"; }
systemctl() {
  case "$1 ${2-}" in
    "show --property=IPAddressDeny") echo "$ADDRESS_DENY" ;;
    "show --property=IPAddressAllow") echo "$ADDRESS_ALLOW" ;;
    "show --property=Slice")
      case $5 in
        user@*) echo user-990.slice ;;
        user-*) echo user.slice ;;
        user.slice) echo -.slice ;;
      esac ;;
    show*) exit 9 ;;
    enable*) echo "made /etc/systemd/system/local-fs.target.wants/$4" >>"$LOG" ;;
    disable*) echo "removed /etc/systemd/system/local-fs.target.wants/$4" >>"$LOG" ;;
    stop*) echo "ran systemctl stop $2" >>"$LOG" ;;
    *) : ;;
  esac
}
user_manager() {
  case "$*" in
    show-environment) echo "XDG_RUNTIME_DIR=/run/user/990" ;;
    "enable podman.socket")
      echo "made $RUNTIME_HOME/.config/systemd/user/sockets.target.wants/podman.socket" >>"$LOG"
      echo "made $RUNTIME_HOME/.config/systemd/user/sockets.target.wants" >>"$LOG" ;;
    *) : ;;
  esac
}
stat() {
  case "$2" in
    '%F %U') echo "directory openseat-runtime" ;;
    *) echo "openseat-runtime 666" ;;
  esac
}
mountpoint() { return 1; }
findmnt() { echo tmpfs; }
run_root_live() { run_root_wanted; }
check_run_root_dropins() { :; }
marked_dropin_ids() { echo 990; }
tmpfs_has_quota() { QUOTA=yes; }
# The real check reads the host's /run: here, a root that is not there.
check_run_root() { tmpfs_has_quota; RUN_ROOT_WANTED="$RUN_ROOT_OPTIONS,$RUN_ROOT_QUOTA"; }
check_job_spools() { :; }
deny_job() { echo "made $4:$RUNTIME_USER" >>"$LOG"; }
state_has() { return 1; }
remove_marked_dropins() {
  for f in user@990.service.d/openseat.conf user@990.service.d/openseat-network.conf user-990.slice.d/openseat-network.conf; do
    echo "removed /etc/systemd/system/$f" >>"$LOG"
  done
  echo "removed /etc/systemd/system/user@990.service.d" >>"$LOG"
  echo "removed /etc/systemd/system/user-990.slice.d" >>"$LOG"
}
installed_socket_dir() { echo /run/openseat-podman; }
check_socket_dir() { :; }
remove_socket_dir() { echo "removed $1" >>"$LOG"; }
stop_runtime_user() { echo "ran stop_runtime_user" >>"$LOG"; }
deny_add() { echo "made $1:$RUNTIME_USER" >>"$LOG"; }
deny_remove() { echo "removed $1:$RUNTIME_USER" >>"$LOG"; }
remove_runtime_link() {
  echo "removed $RUNTIME_HOME/$1/$2" >>"$LOG"
  echo "removed $RUNTIME_HOME/$1" >>"$LOG"
}
wait_for_socket() { :; }
check_controllers() { :; }
check_containers_conf() { :; }
check_running_service() { :; }
check_tree() { :; }
subid_file() { echo "$PWD/sub"; }
as_runtime() { cat >/dev/null; }
STORE=$PWD/store
mkdir -p "$STORE"
write_file() {
  cat >"$STORE/$(printf '%s' "$1" | tr / _)"
  echo "made $1" >>"$LOG"
  CHANGED=1
}
make_dir() { echo "made $1" >>"$LOG"; }
systemd-tmpfiles() {
  local file
  for file; do :; done
  awk '$1 == "d" { print "made " $2 }' "$STORE/$(printf '%s' "$file" | tr / _)" >>"$LOG"
}
write_runtime_file() {
  cat >/dev/null
  echo "made $RUNTIME_HOME/$1/$2" >>"$LOG"
  echo "made $RUNTIME_HOME/$1" >>"$LOG"
}
remove_file() { echo "removed $1" >>"$LOG"; }
remove_tree() { echo "removed $1" >>"$LOG"; }
remove_empty_dir() { echo "removed $1" >>"$LOG"; }
remove_runtime_file() {
  echo "removed $RUNTIME_HOME/$1/$2" >>"$LOG"
  echo "removed $RUNTIME_HOME/$1" >>"$LOG"
}
remove_containers() { echo "ran remove_containers" >>"$LOG"; }
main
"#;
    std::fs::write(dir.path().join("harness"), harness).unwrap();
    let (ok, out) = bash(&["harness"], dir.path());
    assert!(ok, "{out}");
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
    let pick = |word: &str| {
        log.lines()
            .filter_map(|l| l.strip_prefix(word))
            .map(PathBuf::from)
            .collect::<BTreeSet<_>>()
    };
    (pick("made "), pick("removed "), out + &log)
}

/// ZU1, without a host: the undo removes every path the set-up makes, and
/// nothing else. The user, its group, home and ids are left and named.
#[test]
fn the_undo_removes_exactly_what_the_setup_makes() {
    let (made, none, out) = simulate(&setup());
    assert!(none.is_empty(), "the set-up removes {none:?}");
    for path in [
        "/run/openseat-podman",
        "/var/lib/openseat-podman/transfer",
        "/run/openseat-ctr/b",
        TMPFILES_FILE,
        SETUP_FILE,
        "/etc/systemd/system/user@990.service.d/openseat.conf",
        "/etc/systemd/system/user@990.service.d/openseat-network.conf",
        "/var/lib/openseat-runtime/.config/systemd/user/podman.socket.d/openseat.conf",
        "/var/lib/openseat-runtime/.config/systemd/user/podman.service.d/openseat.conf",
        "/var/lib/openseat-runtime/.config/systemd/user/sockets.target.wants/podman.socket",
        CONTAINERS_CONF,
        MOUNTS_FILE,
        "/etc/systemd/system/user-990.slice.d/openseat-network.conf",
        "/etc/systemd/system/run-openseat\\x2dctr.mount",
        "/etc/systemd/system/local-fs.target.wants/run-openseat\\x2dctr.mount",
        "/etc/cron.deny:openseat-runtime",
        "/etc/at.deny:openseat-runtime",
        SETUP_STATE,
    ] {
        assert!(made.contains(Path::new(path)), "{path}: {made:?}\n{out}");
    }
    assert!(out.contains("ran loginctl enable-linger -- openseat-runtime"));
    let (none, removed, out) = simulate(&undo());
    assert!(none.is_empty(), "the undo makes {none:?}");
    assert!(out.contains("ran remove_containers"), "{out}");
    assert!(
        out.contains("ran loginctl disable-linger -- openseat-runtime"),
        "{out}"
    );
    for path in &made {
        assert!(
            removed.iter().any(|r| path.starts_with(r)),
            "the undo leaves {} that the set-up made",
            path.display()
        );
    }
    for path in &removed {
        assert!(
            made.contains(path),
            "the undo removes {}, which the set-up did not make",
            path.display()
        );
    }
    assert!(
        out.contains("left for you: the user openseat-runtime (id 990)"),
        "{out}"
    );
    assert!(out.contains("the home /var/lib/openseat-runtime"), "{out}");
    // L5, C115(2): every process of the runtime user ends, and the
    // runtime root is unmounted, before the trees go.
    let at = |line: &str| out.find(line).unwrap_or_else(|| panic!("{line}: {out}"));
    let gone = at("removed /var/lib/openseat-podman\n");
    assert!(at("ran stop_runtime_user") < gone);
    assert!(at("removed /etc/systemd/system/local-fs.target.wants/run-openseat") < gone);
    assert!(
        at("removed /etc/systemd/system/local-fs.target.wants/run-openseat")
            < at("removed /run/openseat-ctr\n")
    );
}

#[test]
fn the_scripts_need_only_the_keys_they_take() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(&path, "[isolation]\nuid_range = [70000, 70100]\n").unwrap();
    let script = print_setup(&path, Script::Setup, None).unwrap();
    assert!(script.contains("HELPER_FIRST='70000'"));
    assert!(script.contains("HELPER_LAST='70100'"));
    assert!(print_setup(&path, Script::Undo, None).is_ok());
    std::fs::write(&path, "[isolation]\nuid_range = [70100, 70000]\n").unwrap();
    assert!(print_setup(&path, Script::Setup, None).is_err());
    std::fs::write(&path, "unknown = 1\n").unwrap();
    assert!(print_setup(&path, Script::Setup, None).is_err());
    std::fs::write(&path, "[server]\ndata_dir = \"/var/lib/openseat-podman\"\n").unwrap();
    assert!(print_setup(&path, Script::Undo, None).is_err());
}

#[test]
fn the_scripts_take_the_podman_entry_of_the_configuration() {
    // Without a `podman` entry: the defaults, which are the configuration's.
    assert_eq!(
        Settings::default(),
        Settings::from_config(&PodmanConfig::default())
    );
    let none = HubConfig::default();
    assert_eq!(Settings::of_hub(&none), Settings::default());
    // With one: its socket, runtime user and accepted version.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(
        &path,
        "[isolation]\nuid_range = [70000, 70100]\n\n\
         [[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n\
         [[backends]]\nname = \"containers\"\nkind = \"podman\"\n\
         [backends.podman]\nsocket = \"/run/openseat-ctr-api/api.sock\"\n\
         runtime_user = \"openseat-ctr\"\naccept_version = \"5.4.2\"\n",
    )
    .unwrap();
    let script = print_setup(&path, Script::Setup, None).unwrap();
    assert!(script.contains("RUNTIME_USER='openseat-ctr'"), "{script}");
    assert!(script.contains("SOCKET='/run/openseat-ctr-api/api.sock'"));
    assert!(script.contains("SOCKET_DIR='/run/openseat-ctr-api'"));
    assert!(script.contains("ACCEPT_VERSION='5.4.2'"));
    let undo = print_setup(&path, Script::Undo, None).unwrap();
    assert!(undo.contains("RUNTIME_USER='openseat-ctr'"));
    // An entry of the kind without the table: the defaults.
    std::fs::write(
        &path,
        "[isolation]\nuid_range = [70000, 70100]\n\n\
         [[backends]]\nname = \"containers\"\nkind = \"podman\"\ndefault = true\n",
    )
    .unwrap();
    let script = print_setup(&path, Script::Setup, None).unwrap();
    assert!(script.contains(&format!(
        "RUNTIME_USER='{}'",
        openseat_types::podman::DEFAULT_RUNTIME_USER
    )));
    // A configured socket the set-up cannot hold is refused, as before.
    std::fs::write(
        &path,
        "[[backends]]\nname = \"containers\"\nkind = \"podman\"\ndefault = true\n\
         [backends.podman]\nsocket = \"/var/run.sock\"\n",
    )
    .unwrap();
    assert!(print_setup(&path, Script::Undo, None).is_err());
}

/// With two `podman` entries the printed set-up asks which, and
/// `--backend` names it (C125(3)).
#[test]
fn two_podman_entries_are_set_up_one_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(
        &path,
        "[isolation]\nuid_range = [70000, 70100]\n\n\
         [[backends]]\nname = \"one\"\nkind = \"podman\"\ndefault = true\n\
         [backends.podman]\nsocket = \"/run/openseat-one/api.sock\"\nruntime_user = \"openseat-one\"\n\n\
         [[backends]]\nname = \"two\"\nkind = \"podman\"\n\
         [backends.podman]\nsocket = \"/run/openseat-two/api.sock\"\nruntime_user = \"openseat-two\"\n",
    )
    .unwrap();
    for script in [Script::Setup, Script::Undo] {
        let asked = print_setup(&path, script, None).unwrap_err();
        assert!(asked.contains("--backend"), "{asked}");
        assert!(
            asked.contains("`one`") && asked.contains("`two`"),
            "{asked}"
        );
    }
    assert!(
        print_recover(&path, None)
            .unwrap_err()
            .contains("--backend")
    );
    let two = print_setup(&path, Script::Undo, Some("two")).unwrap();
    assert!(two.contains("RUNTIME_USER='openseat-two'"), "{two}");
    let one = print_setup(&path, Script::Undo, Some("one")).unwrap();
    assert!(one.contains("RUNTIME_USER='openseat-one'"), "{one}");
    let none = print_setup(&path, Script::Undo, Some("three")).unwrap_err();
    assert!(none.contains("`three`"), "{none}");
}

/// The set-up's rules are the configuration's (C125(3)): what one refuses
/// the other refuses, by the same functions.
#[test]
fn the_set_up_refuses_what_the_configuration_refuses() {
    for (socket, user) in [
        ("/run/podman/podman.sock", "openseat-ctr"),
        ("/run/openseat-ctr/../x.sock", "openseat-ctr"),
        ("/run/openseat-ctr/api.sock", "root"),
        ("/run/openseat-ctr/api.sock", "nobody"),
        (
            "/run/openseat-ctr/api.sock",
            openseat_types::podman::HUB_USER,
        ),
    ] {
        let settings = Settings {
            socket: socket.into(),
            runtime_user: user.into(),
            ..Settings::default()
        };
        let set_up = settings.check().unwrap_err();
        let configured =
            openseat_types::podman::check_settings(Path::new(socket), user, None).unwrap_err();
        assert_eq!(set_up, configured);
    }
}

/// Runs `commands` after the script's functions, sourced, and `prelude`
/// (stubs and values) in a directory of the test's own.
fn run_in(script: &str, prelude: &str, commands: &str) -> (bool, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("body"), body(script)).unwrap();
    let harness = format!("set -eu\n. ./body\n{prelude}\n{commands}\n");
    std::fs::write(dir.path().join("harness"), harness).unwrap();
    let (ok, out) = bash(&["harness"], dir.path());
    (ok, out, dir)
}

const EXEC_SHOWN: &str = "{ path=/usr/bin/podman ; argv[]=/usr/bin/podman --log-level=info \
    --default-mounts-file=/etc/openseat/podman-mounts.conf system service ; ignore_errors=no ; \
    start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }";

/// C113, C115(4), M6: the set-up's check of the configuration refuses
/// each way another file could be read, a second start command, and files
/// others could change; it reads the unit's variables as whole tokens.
#[test]
fn the_check_of_the_configuration_file_names_what_is_wrong() {
    // One case: ENV is podman.service's Environment, MGR the manager's
    // environment, FILES its EnvironmentFiles, EXEC its ExecStart, STAT
    // the files' owner and mode, DSTAT their directory's, MOUNTS the
    // mounts file's content.
    let case = |env: &str,
                mgr: &str,
                files: &str,
                exec: &str,
                stat: &str,
                dstat: &str,
                mounts: &str| {
        let prelude = format!(
            r#"
mkdir -p etc
: > etc/podman-containers.conf
printf '%s' {mounts} > etc/podman-mounts.conf
CONTAINERS_CONF=$PWD/etc/podman-containers.conf
MOUNTS_FILE=$PWD/etc/podman-mounts.conf
user_manager() {{
  case "$*" in
    "show --property=Environment --value podman.service") printf '%s\n' "$(printf '%s' {env} | sed "s|@|$CONTAINERS_CONF|g")" ;;
    "show --property=EnvironmentFiles --value podman.service") printf '%s\n' {files} ;;
    "show --property=ExecStart --value podman.service") printf '%s\n' {exec} ;;
    show-environment) printf '%s\n' {mgr} ;;
    *) exit 9 ;;
  esac
}}
stat() {{
  case "$4" in
    "$CONTAINERS_CONF" | "$MOUNTS_FILE") echo {stat} ;;
    *) echo {dstat} ;;
  esac
}}"#,
            env = quote(env),
            mgr = quote(mgr),
            files = quote(files),
            exec = quote(exec),
            stat = quote(stat),
            dstat = quote(dstat),
            mounts = quote(mounts),
        );
        let (ok, out, _dir) = run_in(&setup(), &prelude, "check_containers_conf\necho checked");
        (ok, out)
    };
    let good = "LOGGING=--log-level=info CONTAINERS_CONF=@";
    let r = "root root 644";
    let d = "root 755";
    let (ok, out) = case(good, "HOME=/x", "", EXEC_SHOWN, r, d, "");
    assert!(ok && out.contains("checked"), "{out}");
    let two_execs = format!("{EXEC_SHOWN} {EXEC_SHOWN}");
    let hooks = EXEC_SHOWN.replace("--log-level=info", "--hooks-dir=/x");
    for (env, mgr, files, exec, stat, dstat, mounts, said) in [
        ("", "", "", EXEC_SHOWN, r, d, "", "0 times"),
        (
            "CONTAINERS_CONF=@ CONTAINERS_CONF=/home/x.conf",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "sets CONTAINERS_CONF;",
        ),
        (
            "CONTAINERS_CONF=@ CONTAINERS_CONF=@",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "2 times",
        ),
        (
            "CONTAINERS_CONF=@ CONTAINERS_CONF_OVERRIDE=/x",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "CONTAINERS_CONF_OVERRIDE",
        ),
        (
            "CONTAINERS_CONF=@ CONTAINERS_STORAGE_CONF=/x",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "CONTAINERS_STORAGE_CONF",
        ),
        (
            "CONTAINERS_CONF=@ CONTAINERS_REGISTRIES_CONF=/x",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "CONTAINERS_REGISTRIES_CONF",
        ),
        // A value with a space, as systemd may quote it, and as it may not.
        (
            "\"CONTAINERS_CONF=/x/a CONTAINERS_CONF=@\"",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "unambiguously",
        ),
        (
            "CONTAINERS_CONF=@ LOGGING=--log-level=info --hooks-dir=/x",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "sets --hooks-dir",
        ),
        (
            "CONTAINERS_CONF=@ HTTP_PROXY=x",
            "",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "sets HTTP_PROXY",
        ),
        (
            good,
            "CONTAINERS_CONF_OVERRIDE=/x",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "CONTAINERS_ variable",
        ),
        (
            good,
            "CONTAINERS_STORAGE_CONF=/x",
            "",
            EXEC_SHOWN,
            r,
            d,
            "",
            "CONTAINERS_ variable",
        ),
        (
            good,
            "",
            "/etc/x.env",
            EXEC_SHOWN,
            r,
            d,
            "",
            "environment file",
        ),
        (good, "", "", &two_execs, r, d, "", "alone"),
        (good, "", "", &hooks, r, d, "", "alone"),
        (good, "", "", "", r, d, "", "alone"),
        (
            good,
            "",
            "",
            EXEC_SHOWN,
            "openseat-runtime root 644",
            d,
            "",
            "root root 644",
        ),
        (
            good,
            "",
            "",
            EXEC_SHOWN,
            "root root 664",
            d,
            "",
            "root root 644",
        ),
        (
            good,
            "",
            "",
            EXEC_SHOWN,
            r,
            "root 775",
            "",
            "writable by root alone",
        ),
        (
            good,
            "",
            "",
            EXEC_SHOWN,
            r,
            "openseat 755",
            "",
            "writable by root alone",
        ),
        (good, "", "", EXEC_SHOWN, r, d, "/etc:/x\n", "not empty"),
    ] {
        let (ok, out) = case(env, mgr, files, exec, stat, dstat, mounts);
        assert!(
            !ok,
            "accepted {env} {mgr} {files} {exec} {stat} {dstat}: {out}"
        );
        assert!(out.contains(said), "{said}: {out}");
    }
}

/// M6, L4: an API service that runs with another variable of Podman's,
/// another command, or a configuration file that changed since it started
/// is stopped; one that runs as step 9 says is left.
#[test]
fn a_service_that_runs_otherwise_is_stopped() {
    let case = |env: &str, changed: &str| {
        let prelude = format!(
            r#"
PODMAN_SERVICE="sleep 30"
CONF_CHANGED={changed}
env -i {env} sleep 30 &
PID=$!
user_manager() {{
  case "$*" in
    "show --property=MainPID --value podman.service") echo "$PID" ;;
    "stop podman.service") echo "ran stop" ;;
    *) exit 9 ;;
  esac
}}"#
        );
        let (ok, out, _dir) = run_in(
            &setup(),
            &prelude,
            "sleep 0.2\ncheck_running_service\nkill $PID",
        );
        assert!(ok, "{out}");
        out.contains("ran stop")
    };
    let conf = format!("CONTAINERS_CONF={CONTAINERS_CONF}");
    assert!(!case(&conf, "0"));
    assert!(case(&conf, "1"));
    assert!(case("A=b", "0"));
    assert!(case(&format!("{conf} CONTAINERS_CONF_OVERRIDE=/x"), "0"));
    assert!(case(&format!("{conf} CONTAINERS_STORAGE_CONF=/x"), "0"));
    // A command other than the one the drop-in starts.
    let (ok, out, _dir) = run_in(
        &setup(),
        &format!(
            r#"
PODMAN_SERVICE="/usr/bin/podman system service"
CONF_CHANGED=0
env -i {conf} sleep 30 &
PID=$!
user_manager() {{ case "$*" in "show --property=MainPID --value podman.service") echo "$PID" ;; *) echo "ran $*" ;; esac; }}"#
        ),
        "sleep 0.2\ncheck_running_service\nkill $PID",
    );
    assert!(ok && out.contains("ran stop podman.service"), "{out}");
    // Step 9 records whether either file changed.
    for (first, second, expected) in [("0", "0", "0"), ("1", "0", "1"), ("0", "1", "1")] {
        let prelude = format!(
            r#"
N=0
write_file() {{ cat >/dev/null; N=$((N + 1)); if [ "$N" = 1 ]; then CHANGED={first}; else CHANGED={second}; fi; }}
write_runtime_file() {{ cat >/dev/null; }}
user_manager() {{ :; }}
check_containers_conf() {{ :; }}"#
        );
        let (ok, out, _dir) = run_in(
            &setup(),
            &prelude,
            "step_containers_conf\necho \"conf changed $CONF_CHANGED\"",
        );
        assert!(
            ok && out.contains(&format!("conf changed {expected}")),
            "{out}"
        );
    }
}

/// C115(5): the runtime user is added to cron.deny and at.deny once, after
/// the set-up's mark; the undo removes those two lines and no other.
#[test]
fn the_deny_files_get_one_line_and_lose_only_it() {
    let prelude = r#"
install() { : > "${@: -1}"; chmod 0644 "${@: -1}"; }
say() { :; }"#;
    let commands = r#"
printf 'daemon\nbin\n' > deny
cp deny deny.before
printf 'nobody' > nonl
deny_add deny
deny_add deny
deny_add new
deny_add nonl
printf 'openseat-runtime\n' > own
deny_add own
cat deny; echo ---; cat new; echo ---; cat nonl; echo ---
deny_remove deny
deny_remove new
deny_remove nonl
deny_remove own
cmp deny deny.before && echo same
printf '[%s]\n' "$(cat new)" "$(cat nonl)" "$(cat own)"
ln -s deny link
deny_add link"#;
    // The set-up's deny_add, then the undo's deny_remove.
    let both = format!("{}\n{}", body(&setup()), undo());
    let (ok, out, _dir) = run_in(&both, prelude, commands);
    assert!(!ok, "a link was taken: {out}");
    let mark = DENY_MARK;
    assert!(
        out.starts_with(&format!(
            "daemon\nbin\n{mark}\nopenseat-runtime\n---\n{mark}\nopenseat-runtime\n---\nnobody\n{mark}\nopenseat-runtime\n---\n"
        )),
        "{out}"
    );
    assert!(
        out.contains("same\n[]\n[nobody]\n[openseat-runtime]\n"),
        "{out}"
    );
    assert!(out.contains("link is not a plain file"), "{out}");
    // The undo has the same remover.
    let (ok, out, _dir) = run_in(
        &undo(),
        "say() { :; }",
        &format!("printf 'a\\n%s\\nopenseat-runtime\\nb\\n' '{mark}' > f\ndeny_remove f\ncat f"),
    );
    assert!(ok && out == "a\nb\n", "{out}");
}

/// C115(3): the socket's directory is one the installed set-up made, or
/// new; the undo takes it from the installed tmpfiles file and removes
/// only a directory of the set-up's names.
#[test]
fn the_socket_directory_is_only_the_setups_own() {
    let case = |tmpfiles: &str, socket_dir: &str| {
        let prelude = format!(
            "TMPFILES_FILE=$PWD/tmpfiles\nSOCKET_DIR={}\nprintf '%s' {} > tmpfiles",
            quote(socket_dir),
            quote(tmpfiles)
        );
        let (ok, out, _dir) = run_in(&setup(), &prelude, "check_socket_dir\necho fine");
        (ok, out)
    };
    let mark = SETUP_MARK;
    let ours = format!("{mark}\nd /run/openseat-podman 0750 openseat-runtime openseat -\n");
    // New, and not yet installed.
    assert!(case("", "/run/openseat-nothing-here").0);
    assert!(
        case(&ours, "/run/openseat-nothing-here")
            .1
            .contains("the set-up made /run/openseat-podman")
    );
    // An existing directory the set-up did not make (/run exists here).
    let (ok, out) = case("", "/run");
    assert!(!ok && out.contains("this set-up did not make it"), "{out}");
    // A tmpfiles file naming a system directory is not believed.
    let (ok, out) = case(
        &format!("{mark}\nd /run/dbus 0750 x y -\n"),
        "/run/openseat-podman",
    );
    assert!(!ok && out.contains("not one the set-up makes"), "{out}");
    // A file without the set-up's mark names nothing.
    let (ok, out, _dir) = run_in(
        &undo(),
        "TMPFILES_FILE=$PWD/t\nprintf 'd /run/openseat-x 0750 a b -\\n' > t",
        "echo \"[$(installed_socket_dir)]\"",
    );
    assert!(ok && out.contains("[]"), "{out}");
    let (ok, out, _dir) = run_in(
        &undo(),
        &format!("TMPFILES_FILE=$PWD/t\nprintf '%s' {} > t", quote(&ours)),
        "echo \"[$(installed_socket_dir)]\"",
    );
    assert!(ok && out.contains("[/run/openseat-podman]"), "{out}");
    // The undo's remover refuses any other directory.
    for path in [
        "/run/dbus",
        "/run/openseat-x/y",
        "/run",
        "/var/lib/openseat",
    ] {
        let (ok, out, _dir) = run_in(&undo(), "", &format!("remove_tree {path}"));
        assert!(!ok && out.contains("will not remove"), "{path}: {out}");
    }
    // A socket directory owned by another user is left.
    let (ok, out, _dir) = run_in(
        &undo(),
        "stat() { echo 'directory root'; }\nremove_tree() { echo \"removed $1\"; }",
        "remove_socket_dir /run",
    );
    assert!(
        ok && out.contains("left /run") && !out.contains("removed"),
        "{out}"
    );
}

/// L6, L11: an existing runtime user with other groups, a group with other
/// members, a login shell, another account's home, or an old home without
/// its user is refused.
#[test]
fn the_runtime_user_is_alone_in_its_group() {
    let case = |passwd: &str, groups: &str, members: &str, others: &str, home_exists: bool| {
        let prelude = format!(
            r#"
RUNTIME_HOME=$PWD/home
{mkhome}
getent() {{
  case "$1 ${{2-}}" in
    "passwd openseat-runtime") [ -n {passwd} ] && printf '%s\n' {passwd} | sed "s|@|$RUNTIME_HOME|" ;;
    "passwd openseat") echo "openseat:x:991:991::/var/lib/openseat:/usr/sbin/nologin" ;;
    "group openseat-runtime") echo "openseat-runtime:x:990:"{members} ;;
    "group openseat") echo "openseat:x:991:" ;;
    "passwd ") printf 'root:x:0:0\nopenseat-runtime:x:990:990\n%s' {others} ;;
    *) return 2 ;;
  esac
}}
id() {{ echo {groups}; }}
groupadd() {{ :; }}
useradd() {{ echo "ran useradd"; }}
install() {{ :; }}
say() {{ echo "$*"; }}"#,
            mkhome = if home_exists { "mkdir home" } else { "" },
            passwd = quote(passwd),
            groups = quote(groups),
            members = quote(members),
            others = quote(others),
        );
        let (ok, out, _dir) = run_in(&setup(), &prelude, "step_user");
        (ok, out)
    };
    let user = "openseat-runtime:x:990:990::@:/usr/sbin/nologin";
    let (ok, out) = case(user, "openseat-runtime", "", "", true);
    assert!(ok, "{out}");
    for (passwd, groups, members, others, home, said) in [
        (
            user,
            "openseat-runtime sudo",
            "",
            "",
            true,
            "in the groups openseat-runtime sudo",
        ),
        (
            user,
            "openseat-runtime openseat",
            "",
            "",
            true,
            "member of the group openseat",
        ),
        (
            user,
            "openseat-runtime",
            "alice",
            "",
            true,
            "has the members alice",
        ),
        (
            user,
            "openseat-runtime",
            "",
            "bob:x:1001:990\n",
            true,
            "the users bob",
        ),
        (
            "openseat-runtime:x:990:990::@:/bin/bash",
            "openseat-runtime",
            "",
            "",
            true,
            "login shell",
        ),
        (
            "openseat-runtime:x:990:990::/usr/sbin:/usr/sbin/nologin",
            "openseat-runtime",
            "",
            "",
            true,
            "the home of",
        ),
        // No user yet, and an old home: refused before useradd.
        (
            "",
            "openseat-runtime",
            "",
            "",
            true,
            "the home of an earlier runtime user",
        ),
    ] {
        let (ok, out) = case(passwd, groups, members, others, home);
        assert!(!ok, "accepted {said}: {out}");
        assert!(out.contains(said), "{said}: {out}");
        assert!(!out.contains("ran useradd"), "{out}");
    }
}

/// L1: a value the runtime user controls reaches root's terminal as
/// printable text only, from a message and from a command run as it.
#[test]
fn escape_sequences_do_not_reach_roots_terminal() {
    let prelude = r#"
runtime_uid() { echo 990; }
systemd-run() { printf 'out\033]0;x\007put\n'; printf 'err\033[2Jor\n' >&2; return 3; }"#;
    let commands = r#"
say "a $(printf '\033[31m')b"
( die "c $(printf '\033')d" ) || echo "died $?"
rc=0
as_runtime true || rc=$?
echo "rc $rc""#;
    let (ok, out, _dir) = run_in(&setup(), prelude, commands);
    assert!(ok, "{out}");
    assert!(!out.contains('\u{1b}') && !out.contains('\u{7}'), "{out:?}");
    assert!(out.contains("a [31mb") && out.contains("died 1"), "{out}");
    assert!(
        out.contains("out]0;xput") && out.contains("err[2Jor"),
        "{out}"
    );
    assert!(out.contains("rc 3"), "{out}");
}

/// L2, C115(5): step 5 writes the rules on the manager and on the slice,
/// and requires every entry in what systemd shows for each.
#[test]
fn every_entry_of_the_address_rules_is_checked() {
    let case = |missing: &str| {
        let prelude = format!(
            r#"
runtime_uid() {{ echo 990; }}
make_dir() {{ :; }}
write_file() {{ echo "wrote $1"; cat; }}
systemctl() {{
  case "$1 ${{2-}}" in
    "show --property=IPAddressDeny") printf '%s\n' "$ADDRESS_DENY" | tr ' ' '\n' | grep -vxF -- {missing} | tr '\n' ' ' ;;
    "show --property=IPAddressAllow") echo "$ADDRESS_ALLOW" ;;
    "show --property=Slice") : ;;
    *) : ;;
  esac
}}"#,
            missing = quote(missing)
        );
        let (ok, out, _dir) = run_in(&rules(), &prelude, "step_network");
        (ok, out)
    };
    let (ok, out) = case("none-missing");
    assert!(ok, "{out}");
    assert!(out.contains("wrote /etc/systemd/system/user@990.service.d/openseat-network.conf"));
    assert!(out.contains("wrote /etc/systemd/system/user-990.slice.d/openseat-network.conf"));
    assert!(
        out.contains("[Service]") && out.contains("[Slice]"),
        "{out}"
    );
    for entry in [
        "198.51.100.7/32",
        "fd00:ec2::254/128",
        "100.100.100.200/32",
        "2001:db8::5/128",
    ] {
        let (ok, out) = case(entry);
        assert!(
            !ok && out.contains(&format!("{entry} is missing")),
            "{entry}: {out}"
        );
    }
}

/// The quota options as the kernel shows them on the runtime root.
const LIVE_QUOTA: &str =
    ",usrquota,usrquota_block_hardlimit=100663296,usrquota_inode_hardlimit=196608";

/// C115(2), E4, E14: the runtime root's unit, with quotas where the
/// kernel has them, the warning where it has not; a root mounted otherwise
/// is refused before anything is installed, and so is one that holds
/// files under no mount; the undo refuses a root still mounted.
#[test]
fn the_runtime_root_is_a_bounded_tmpfs() {
    let case = |quota: bool| {
        let prelude = format!(
            r#"
tmpfs_has_quota() {{ QUOTA={quota}; }}
RUN_ROOT=$PWD/root
mountpoint() {{ false; }}
findmnt() {{ echo "tmpfs rw,nosuid,nodev,noexec,relatime rw,size=524288k,nr_inodes=1048576,mode=710{live_quota}"; }}
write_file() {{ cat; CHANGED=1; }}
systemctl() {{ case $1 in show) : ;; *) echo "ran systemctl $*" ;; esac; }}"#,
            quota = if quota { "yes" } else { "no" },
            live_quota = if quota { LIVE_QUOTA } else { "" },
        );
        let (ok, out, _dir) = run_in(&setup(), &prelude, "check_run_root\nstep_run_root");
        (ok, out)
    };
    let (ok, out) = case(true);
    assert!(ok, "{out}");
    assert!(
        out.contains(
            "Options=mode=0710,nosuid,nodev,noexec,size=512m,nr_inodes=1048576,usrquota,\
         usrquota_block_hardlimit=96m,usrquota_inode_hardlimit=196608\n"
        ),
        "{out}"
    );
    assert!(out.contains("Before=local-fs.target umount.target systemd-tmpfiles-setup.service"));
    assert!(
        out.contains("ran systemctl enable --now -- run-openseat\\x2dctr.mount"),
        "{out}"
    );
    assert!(!out.contains("WARNING"));
    // F7: step 12 says what it read of the mount, not what it wanted.
    assert!(
        out.contains("step 12: a tmpfs of its own at ")
            && out.contains("as mounted: tmpfs nosuid=1 nodev=1 noexec=1 size=536870912 inodes=1048576 mode=710 quota=100663296/196608"),
        "{out}"
    );
    let (ok, out) = case(false);
    assert!(
        ok && out.contains("Options=mode=0710,nosuid,nodev,noexec,size=512m,nr_inodes=1048576\n"),
        "{out}"
    );
    assert!(
        out.contains("WARNING: this kernel's tmpfs has no user quotas"),
        "{out}"
    );
    // E4: mounted with the unit as this run writes it, kept; mounted with
    // another unit, or none, refused before anything is installed, also
    // when the script is simply run again.
    let mounted_as = |installed: &str, live: &str, dropins: &str| {
        let prelude = format!(
            "tmpfs_has_quota() {{ QUOTA=yes; }}\nmountpoint() {{ true; }}\nsystemd_dir() {{ echo \"$PWD\"; }}\n\
             findmnt() {{ echo {live}; }}\nsystemctl() {{ echo {dropins}; }}\n{installed}",
            live = quote(live),
            dropins = quote(dropins),
        );
        run_in(&setup(), &prelude, "check_run_root\necho kept")
    };
    let live = format!(
        "tmpfs rw,nosuid,nodev,noexec,relatime rw,size=524288k,nr_inodes=1048576,mode=710{LIVE_QUOTA}"
    );
    let mounted = |installed: &str| mounted_as(installed, &live, "");
    let (ok, out, _dir) = mounted(
        "RUN_ROOT_WANTED=\"$RUN_ROOT_OPTIONS,$RUN_ROOT_QUOTA\"; run_root_unit > \"$RUN_ROOT_UNIT\"",
    );
    assert!(ok && out.contains("kept"), "{out}");
    let (ok, out, _dir) =
        mounted("RUN_ROOT_WANTED=\"$RUN_ROOT_OPTIONS\"; run_root_unit > \"$RUN_ROOT_UNIT\"");
    assert!(!ok && out.contains("Stop the Hub"), "{out}");
    assert!(out.contains("would mount it otherwise"), "{out}");
    let (ok, out, _dir) = mounted(":");
    assert!(!ok && out.contains("Stop the Hub"), "{out}");
    // F7: the unit file as this run writes it, but the mount remounted
    // larger, or another mode, or no quota: refused, naming what it is.
    let same =
        "RUN_ROOT_WANTED=\"$RUN_ROOT_OPTIONS,$RUN_ROOT_QUOTA\"; run_root_unit > \"$RUN_ROOT_UNIT\"";
    for (from, to) in [
        ("size=524288k", "size=4g"),
        ("nr_inodes=1048576", "nr_inodes=2097152"),
        ("mode=710", "mode=755"),
        (
            ",usrquota_inode_hardlimit=196608",
            ",usrquota_inode_hardlimit=1000000",
        ),
        (LIVE_QUOTA, ""),
        ("noexec,", ""),
    ] {
        let changed = live.replace(from, to);
        assert_ne!(changed, live, "{from}");
        let (ok, out, _dir) = mounted_as(same, &changed, "");
        assert!(!ok && out.contains("is mounted as tmpfs"), "{from}: {out}");
    }
    // F7: a drop-in of the mount unit, mounted or not.
    let (ok, out, _dir) = mounted_as(
        same,
        &live,
        "/etc/systemd/system/run-openseat\\x2dctr.mount.d/size.conf",
    );
    assert!(!ok && out.contains("has drop-ins"), "{out}");
    // E4: a plain directory under the mount point; the empty directories
    // of tmpfiles alone are no hindrance.
    let plain = |make: &str| {
        let prelude = format!(
            "tmpfs_has_quota() {{ QUOTA=yes; }}\nmountpoint() {{ false; }}\nsystemctl() {{ :; }}\nRUN_ROOT=$PWD/root\nmkdir -p root\n{make}"
        );
        run_in(&setup(), &prelude, "check_run_root\necho fine")
    };
    assert!(plain("").0);
    assert!(plain("mkdir root/i root/h root/b").0);
    for make in [
        "mkdir -p root/i/x",
        "touch root/env",
        "mkdir root/q",
        "mkdir root/i; touch root/i/s",
    ] {
        let (ok, out, _dir) = plain(make);
        assert!(!ok && out.contains("is no mount point"), "{make}: {out}");
    }
    let (ok, out, _dir) = run_in(
        &setup(),
        "tmpfs_has_quota() { QUOTA=yes; }\nmountpoint() { false; }\nsystemctl() { :; }\nRUN_ROOT=$PWD/root\nln -s / root",
        "check_run_root",
    );
    assert!(!ok && out.contains("is not a directory"), "{out}");
    // Not a tmpfs after the start, or not with the wanted options.
    for live in [
        "ext4 rw rw",
        "tmpfs rw,nosuid,nodev,noexec rw,size=4g,mode=710",
    ] {
        let (ok, out, _dir) = run_in(
            &setup(),
            &format!(
                "QUOTA=no\nRUN_ROOT_WANTED=$RUN_ROOT_OPTIONS\nfindmnt() {{ echo {}; }}\nwrite_file() {{ cat >/dev/null; CHANGED=1; }}\nsystemctl() {{ :; }}",
                quote(live)
            ),
            "step_run_root",
        );
        assert!(
            !ok && out.contains("is not mounted as the set-up mounts it"),
            "{live}: {out}"
        );
    }
    // E14: the probe's own limits are within its size, and a probe mount
    // that cannot be undone stops the script.
    let (ok, out, _dir) = run_in(
        &setup(),
        "mount() { echo \"mount $*\"; }\numount() { return 1; }",
        "tmpfs_has_quota\necho \"quota $QUOTA\"",
    );
    assert!(
        !ok && out.contains("could not unmount the probe mount"),
        "{out}"
    );
    assert!(
        out.contains("size=1m,usrquota,usrquota_block_hardlimit=1m,usrquota_inode_hardlimit=64"),
        "{out}"
    );
    let (ok, out, _dir) = run_in(
        &setup(),
        "mount() { return 32; }",
        "tmpfs_has_quota\necho \"quota $QUOTA\"",
    );
    assert!(ok && out.contains("quota no"), "{out}");
    // The undo: a root still mounted after the unit stopped is refused.
    let (ok, out, _dir) = run_in(
        &undo(),
        "systemctl() { echo \"ran systemctl $*\"; }\nmountpoint() { true; }",
        "unmount_run_root",
    );
    assert!(!ok && out.contains("still a mount point"), "{out}");
    assert!(
        out.contains("ran systemctl disable --now -- run-openseat\\x2dctr.mount"),
        "{out}"
    );
}

/// E3: the runtime user's manager does not start without the tmpfs.
#[test]
fn the_manager_needs_the_runtime_root() {
    let (ok, out, _dir) = run_in(
        &setup(),
        "runtime_uid() { echo 990; }\nmake_dir() { :; }\nwrite_file() { echo \"wrote $1\"; cat; CHANGED=1; }",
        "step_delegate",
    );
    assert!(ok, "{out}");
    let unit = out
        .split("wrote /etc/systemd/system/user@990.service.d/openseat.conf\n")
        .nth(1)
        .unwrap();
    let unit_section = unit.split("[Service]").next().unwrap();
    assert!(
        unit_section.contains("[Unit]\nRequiresMountsFor=/run/openseat-ctr\n"),
        "{out}"
    );
    assert!(
        unit.contains("[Service]\nDelegate=cpu memory pids\n"),
        "{out}"
    );
}

/// E2: no allow list on the way to the manager may allow what the rules
/// deny; the shell's reading of the lists agrees with the Hub's own
/// (`allowed_against_rules`, for 4.3-F).
#[test]
fn an_allow_list_may_not_open_the_rules() {
    let deny = rules()
        .lines()
        .find_map(|l| l.strip_prefix("ADDRESS_DENY='"))
        .and_then(|l| l.strip_suffix('\''))
        .unwrap()
        .to_owned();
    let allowed = [
        "169.254.1.1/32",
        "10.0.0.0/8",
        "192.0.2.0/24",
        "0.0.0.0/0",
        "::/0",
        "127.0.0.0/8",
        "::1/128",
        "2001:db8::/32",
        "2001:db8:0:1::/64",
        "fd00::/8",
        "fd20:ce::/32",
        "168.63.0.0/16",
        "169.254.169.254/32",
        "x/8",
        "1.2.3.4/33",
        "2001:db8::5",
        "fe80::1/128",
        "100.100.100.201/32",
        "198.51.100.6/31",
        "198.51.100.0/30",
        "::ffff:198.51.100.7/128",
        "fd00:c1::a9fe:a9fe",
        "fd00:c1::a9fe:a9ff/128",
        "1:2:3:4:5:6:7:8:9/128",
    ];
    let (ok, out, _dir) = run_in(
        &rules(),
        "",
        &format!(
            "printf '%s\\n' {} | allow_overlaps $ADDRESS_DENY",
            allowed.join(" ")
        ),
    );
    assert!(ok, "{out}");
    let mut shell: Vec<&str> = out.lines().collect();
    // F2: its last line says it read the whole list.
    assert_eq!(shell.pop(), Some("#checked"), "{out}");
    let hub = openseat_types::podman::allowed_against_rules(&deny, &allowed.join(" "));
    assert_eq!(shell, hub, "the shell and the Hub disagree");
    assert_eq!(
        shell,
        [
            "192.0.2.0/24",
            "0.0.0.0/0",
            "::/0",
            "2001:db8::/32",
            "fd00::/8",
            "fd20:ce::/32",
            "168.63.0.0/16",
            "169.254.169.254/32",
            "x/8",
            "1.2.3.4/33",
            "2001:db8::5",
            "fe80::1/128",
            "198.51.100.6/31",
            "fd00:c1::a9fe:a9fe",
            "1:2:3:4:5:6:7:8:9/128",
        ]
    );
    // The set-up's check walks from the manager to -.slice, and names the
    // unit and the entry. A site's egress policy on user.slice, with the
    // host's own address in it, is refused.
    let case_with = |slice_allow: &str, more: &str| {
        let prelude = format!(
            r#"
{more}
systemctl() {{
  case "$2 $5" in
    "--property=Slice user@990.service") echo user-990.slice ;;
    "--property=Slice user-990.slice") echo user.slice ;;
    "--property=Slice user.slice") echo -.slice ;;
    "--property=IPAddressAllow user.slice") echo {slice_allow} ;;
    "--property=IPAddressAllow -.slice") echo ;;
    "--property=IPAddressAllow "*) echo "$ADDRESS_ALLOW" ;;
    *) echo "unexpected $*" >&2; exit 9 ;;
  esac
  echo "asked $5" >> asked
}}"#,
            slice_allow = quote(slice_allow)
        );
        let (ok, out, dir) = run_in(&rules(), &prelude, "check_allow_lists 990\necho fine");
        let asked = std::fs::read_to_string(dir.path().join("asked")).unwrap_or_default();
        (ok, out, asked)
    };
    let case = |slice_allow: &str| case_with(slice_allow, "");
    // F2: an awk that fails, or that ends before the end of the list,
    // refuses instead of passing.
    for awk in [
        "awk() { return 2; }",
        "awk() { cat >/dev/null; }",
        "awk() { cat >/dev/null; echo 10.0.0.0/8; }",
    ] {
        let (ok, out, _) = case_with("", awk);
        assert!(
            !ok && out.contains("could not check the allow list of user@990.service"),
            "{awk}: {out}"
        );
    }
    let (ok, out, asked) = case("");
    assert!(ok && out.contains("fine"), "{out}");
    for unit in [
        "user@990.service",
        "user-990.slice",
        "user.slice",
        "-.slice",
    ] {
        assert!(asked.contains(&format!("asked {unit}\n")), "{asked}");
    }
    // `localhost`, as systemd shows it.
    let (ok, out, _) = case("10.0.0.0/8 198.51.100.0/24 127.0.0.0/8 ::1/128");
    assert!(!ok, "{out}");
    assert!(
        out.contains("user.slice allows 198.51.100.0/24, which the address rules deny"),
        "{out}"
    );
}

/// E8: the undo finds the set-up's drop-ins by their mark, for any user
/// id, and leaves every other file.
#[test]
fn the_undo_finds_the_drop_ins_without_the_user() {
    let mark = SETUP_MARK;
    let prelude = format!(
        r#"
systemd_dir() {{ echo "$PWD/sys"; }}
mkdir -p sys/user@990.service.d sys/user-990.slice.d sys/user@.service.d sys/user@1000.service.d sys/user-x.slice.d
for f in user@990.service.d/openseat.conf user@990.service.d/openseat-network.conf user-990.slice.d/openseat-network.conf user@.service.d/openseat.conf user-x.slice.d/openseat-network.conf; do
  printf '%s\n[Service]\n' {mark} > "sys/$f"
done
echo other > sys/user@1000.service.d/openseat.conf
echo other > sys/user-990.slice.d/site.conf"#,
        mark = quote(mark)
    );
    let (ok, out, dir) = run_in(&undo(), &prelude, "remove_marked_dropins");
    assert!(ok, "{out}");
    let sys = dir.path().join("sys");
    assert!(!sys.join("user@990.service.d").exists(), "{out}");
    assert!(!sys.join("user-990.slice.d/openseat-network.conf").exists());
    assert!(sys.join("user-990.slice.d/site.conf").exists());
    assert!(sys.join("user@.service.d/openseat.conf").exists());
    assert!(sys.join("user-x.slice.d/openseat-network.conf").exists());
    assert!(sys.join("user@1000.service.d/openseat.conf").exists());
    assert!(out.contains("the set-up did not write it"), "{out}");
}

/// E13: Podman, run by the undo, reads what the API service reads.
#[test]
fn the_undos_podman_reads_the_services_configuration() {
    let prelude = r#"
runtime_uid() { echo 990; }
systemd-run() { printf '[%s]' "$@"; echo; }
CONTAINERS_CONF=$PWD/conf
MOUNTS_FILE=$PWD/mounts"#;
    let (ok, out, _dir) = run_in(
        &undo(),
        prelude,
        "as_runtime /usr/bin/podman ps\n: > conf\n: > mounts\nas_runtime /usr/bin/podman ps\nas_runtime /bin/sh -c x",
    );
    assert!(ok, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(
        !lines[0].contains("CONTAINERS_CONF") && lines[0].ends_with("[--][/usr/bin/podman][ps]"),
        "{out}"
    );
    assert!(
        lines[1].contains("[-p][Environment=CONTAINERS_CONF="),
        "{out}"
    );
    // F5: every unit for the runtime user reaches no address and ends.
    for line in &lines {
        assert!(
            line.contains("[-p][IPAddressDeny=any][-p][RuntimeMaxSec=600]"),
            "{out}"
        );
    }
    assert!(
        lines[1].contains("[--][/usr/bin/podman][--default-mounts-file=")
            && lines[1].ends_with("/mounts][ps]"),
        "{out}"
    );
    assert!(
        !lines[2].contains("CONTAINERS_CONF") && !lines[2].contains("mounts-file"),
        "{out}"
    );
}

/// E5: the runtime user ends refused by cron and at, and nobody else's use
/// of them changes: a deny file is made only where its absence lets every
/// user in, and recorded; where the program is unknown nothing changes.
/// The undo removes the set-up's lines, and a file only when the set-up
/// made it and nothing else is in it.
#[test]
fn cron_and_at_change_nobody_elses_access() {
    let prelude = r#"
SETUP_STATE=$PWD/state
install() { : > "${@: -1}"; chmod 0644 "${@: -1}"; }
write_file() { cat > "$1"; }
say() { echo "$*"; }
job_package() { echo "$PKG"; }
touch program"#;
    let case = |make: &str, tool: &str, package: &str| {
        let commands = format!(
            "{make}\nPKG={package}\ndeny_job {tool} \"$PWD/program\" \"$PWD/allow\" \"$PWD/deny\"\n\
             echo \"[deny: $(cat deny 2>/dev/null | tr '\\n' ' ')]\"\necho \"[state: $(cat state 2>/dev/null | tail -n +2 | tr '\\n' ' ')]\""
        );
        let (ok, out, _dir) = run_in(&setup(), prelude, &commands);
        (ok, out)
    };
    let mark = DENY_MARK;
    // An allow file that leaves the user out: nothing to change.
    let (ok, out) = case("echo alice > allow", "cron", "cron");
    assert!(
        ok && out.contains("[deny: ]") && out.contains("does not name"),
        "{out}"
    );
    let (ok, out) = case("echo openseat-runtime > allow", "at", "at");
    assert!(!ok && out.contains("names openseat-runtime"), "{out}");
    // An existing deny file gets the line, and is not recorded.
    let (ok, out) = case("echo daemon > deny", "at", "at");
    assert!(
        ok && out.contains(&format!("[deny: daemon {mark} openseat-runtime ]")),
        "{out}"
    );
    assert!(out.contains("[state: ]"), "{out}");
    // Neither file. Debian's cron lets everyone in: the file is made.
    let (ok, out) = case("", "cron", "cron");
    assert!(
        ok && out.contains(&format!("[deny: {mark} openseat-runtime ]")),
        "{out}"
    );
    assert!(
        out.contains("/deny ]"),
        "the state records the made file: {out}"
    );
    // at lets root alone in: nothing changes.
    let (ok, out) = case("", "at", "at");
    assert!(
        ok && out.contains("[deny: ]") && out.contains("root alone"),
        "{out}"
    );
    // A program the set-up does not know, or none: nothing changes.
    for (make, package) in [("", "cronie"), ("", ""), ("rm program", "cron")] {
        let (ok, out) = case(make, "cron", package);
        assert!(
            ok && out.contains("[deny: ]") && out.contains("WARNING"),
            "{package}: {out}"
        );
    }
    // The undo.
    let undo_case = |state: &str, content: &str| {
        let prelude = format!(
            "SETUP_STATE=$PWD/state\nsay() {{ echo \"$*\"; }}\nremove_file() {{ rm -f -- \"$1\"; echo \"removed $1\"; }}\n\
             printf '%s\\n' {} > state\nprintf '%s' {} > deny",
            quote(state),
            quote(content)
        );
        let (ok, out, dir) = run_in(&undo(), &prelude, "deny_undo \"$PWD/deny\"");
        let left = std::fs::read_to_string(dir.path().join("deny")).ok();
        (ok, out, left)
    };
    let ours = format!("{mark}\nopenseat-runtime\n");
    // Not recorded as made by the set-up: emptied of its lines, kept.
    let (ok, out, left) = undo_case("created /elsewhere/deny", &ours);
    assert!(ok, "{out}");
    assert_eq!(
        left.as_deref(),
        Some(""),
        "the state names another path: {out}"
    );
    let (ok, out, dir) = run_in(
        &undo(),
        &format!(
            "SETUP_STATE=$PWD/state\nsay() {{ echo \"$*\"; }}\nremove_file() {{ rm -f -- \"$1\"; echo \"removed $1\"; }}\n\
             echo {mark_q} > state\necho \"created $PWD/deny\" >> state\nprintf '%s' {ours_q} > deny",
            mark_q = quote(SETUP_MARK),
            ours_q = quote(&ours)
        ),
        "deny_undo \"$PWD/deny\"",
    );
    // Made by the set-up, nothing else in it: removed.
    assert!(ok && !dir.path().join("deny").exists(), "{out}");
    // Made by it, with a line of someone else's since: left, with that line.
    let (ok, out, dir) = run_in(
        &undo(),
        &format!(
            "SETUP_STATE=$PWD/state\nsay() {{ echo \"$*\"; }}\nremove_file() {{ rm -f -- \"$1\"; }}\n\
             echo \"created $PWD/deny\" > state\nprintf '%s' {ours_q} > deny\necho bob >> deny",
            ours_q = quote(&ours)
        ),
        "deny_undo \"$PWD/deny\"",
    );
    assert!(ok && out.contains("holds lines of others"), "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("deny")).unwrap(),
        "bob\n"
    );
}

/// E5: a job of the runtime user that waits in a spool of cron or at is
/// refused, with its name.
#[test]
fn waiting_jobs_of_the_runtime_user_are_refused() {
    let prelude = r#"
RUNTIME_USER=$(id -un)
job_spools() { printf '%s\n' "$PWD/crontabs" "$PWD/atjobs" "$PWD/none"; }
mkdir crontabs atjobs"#;
    let (ok, out, _dir) = run_in(&setup(), prelude, "check_job_spools\necho clean");
    assert!(ok && out.contains("clean"), "{out}");
    let (ok, out, _dir) = run_in(
        &setup(),
        prelude,
        ": > \"crontabs/$RUNTIME_USER\"\n: > atjobs/a0001501a2b3c4\ncheck_job_spools",
    );
    assert!(!ok, "{out}");
    assert!(
        out.contains("/crontabs/") && out.contains("/atjobs/a0001501a2b3c4"),
        "{out}"
    );
}

/// F10: the owner of a program, from dpkg-query's or rpm's own output;
/// anything but one plain owner is no package, and so changes nothing.
#[test]
fn the_package_of_a_job_program_is_read_from_the_package_manager() {
    let case = |tool: &str, output: &str, status: u8| {
        let prelude = format!(
            "mkdir bin\nfor t in awk head tr cat; do ln -s \"$(command -v $t)\" bin/$t; done\nPATH=$PWD/bin\n\
             {tool}() {{ printf '%s' {output}; return {status}; }}",
            output = quote(output)
        );
        let (ok, out, _dir) = run_in(
            &setup(),
            &prelude,
            "echo \"[$(job_package /usr/bin/crontab)]\"",
        );
        assert!(ok, "{output}: {out}");
        out.trim().to_owned()
    };
    assert_eq!(case("dpkg-query", "cron: /usr/bin/crontab\n", 0), "[cron]");
    assert_eq!(case("dpkg-query", "at: /usr/bin/crontab\n", 0), "[at]");
    // A diversion, two owners, nothing found, another path.
    for (output, status) in [
        (
            "diversion by x from: /usr/bin/crontab\ndiversion by x to: /usr/bin/crontab.real\ncron: /usr/bin/crontab\n",
            0,
        ),
        ("cron, systemd-cron: /usr/bin/crontab\n", 0),
        ("", 1),
        ("cron: /usr/bin/crontab.real\n", 0),
        ("cron: /usr/bin/crontab\nbusybox: /usr/bin/crontab\n", 0),
    ] {
        assert_eq!(case("dpkg-query", output, status), "[]", "{output:?}");
    }
    assert_eq!(case("rpm", "cronie\n", 0), "[cronie]");
    for (output, status) in [
        ("file /usr/bin/crontab is not owned by any package\n", 1),
        ("cronie\nother\n", 0),
    ] {
        assert_eq!(case("rpm", output, status), "[]", "{output:?}");
    }
}

/// F10: no call of as_runtime hands root's terminal to the runtime
/// user: each takes its standard input from /dev/null or a heredoc, or
/// is in a function every caller of which gives one.
#[test]
fn no_command_of_the_runtime_user_reads_roots_terminal() {
    for script in [setup(), undo(), rules()] {
        let lines: Vec<&str> = script.lines().collect();
        let mut calls = 0;
        for (i, line) in lines.iter().enumerate() {
            let code = line.trim_start();
            if code.starts_with('#')
                || code.starts_with("as_runtime()")
                || !code.contains("as_runtime ")
            {
                continue;
            }
            calls += 1;
            // The statement: to the end of a quoted program given to sh.
            let end = if line.trim_end().ends_with("-c '") {
                i + lines[i..]
                    .iter()
                    .position(|l| l.trim_start().starts_with("' sh "))
                    .expect("the end of the program")
            } else {
                i
            };
            let statement = lines[i..=end].join("\n");
            let last = lines[end];
            if last.contains("</dev/null") || last.contains("<<") {
                continue;
            }
            // Otherwise the function hands its own input on: each of its
            // callers must give one.
            let function = lines[..i]
                .iter()
                .rev()
                .find_map(|l| l.strip_suffix("() {"))
                .unwrap_or_else(|| panic!("no function holds {statement}"));
            let callers: Vec<&&str> = lines
                .iter()
                .filter(|l| l.trim_start().starts_with(&format!("{function} ")))
                .collect();
            assert!(!callers.is_empty(), "{function} has no caller");
            for caller in callers {
                assert!(
                    caller.contains("<<")
                        || caller.contains("</dev/null")
                        || caller.contains("< <("),
                    "{caller} hands its standard input to {statement}"
                );
            }
        }
        if script.contains("remove_containers") {
            assert!(calls >= 4, "{calls}");
        }
    }
}

/// F6: when the runtime user is gone, the undo stops each manager whose
/// rules it removes, before it removes them and the trees.
#[test]
fn the_undo_stops_a_manager_whose_rules_it_removes() {
    let mark = SETUP_MARK;
    let prelude = format!(
        r#"
systemd_dir() {{ echo "$PWD/sys"; }}
mkdir -p sys/user@990.service.d sys/user-990.slice.d sys/user@1234.service.d sys/user@77.service.d
for f in user@990.service.d/openseat.conf user-990.slice.d/openseat-network.conf user@1234.service.d/openseat-network.conf; do
  printf '%s\n[Service]\n' {mark} > "sys/$f"
done
echo other > sys/user@77.service.d/openseat.conf"#,
        mark = quote(mark)
    );
    let (ok, out, _dir) = run_in(&undo(), &prelude, "marked_dropin_ids | tr '\\n' ' '");
    assert!(ok, "{out}");
    assert_eq!(out.trim(), "1234 990", "{out}");
    let script = undo();
    let main = &script[script.rfind("\nmain() {").unwrap()..];
    let at = |text: &str| {
        main.find(text)
            .unwrap_or_else(|| panic!("{text} is not in the undo's main"))
    };
    assert!(main.contains("for id in $(marked_dropin_ids); do\n    [ \"$id\" = \"$uid\" ] || stop_runtime_user \"$id\""));
    let stop = at("stop_runtime_user \"$id\"");
    assert!(stop < at("remove_marked_dropins"));
    assert!(stop < at("remove_tree \"$DATA_ROOT\""));
    assert!(stop < at("unmount_run_root"));
    // Not inside the branch for a user that is there.
    assert!(at("say \"there is no user $RUNTIME_USER\"") < stop);
}

/// What stands in for root and its commands where the volumes are made:
/// the directories are real, of this test's user, and who owns each is
/// written down in `owners` (nobody's entry: root's). Each change goes
/// into `log`.
const VOLUMES_HOST: &str = r#"
RUNTIME_GROUP=openseat-runtime
OWNERS=$PWD/owners LOG=$PWD/log
touch "$OWNERS" "$LOG"
owned() { printf '%s %s %s\n' "$(command stat -c %i -- "$1")" "$2" "$3" >>"$OWNERS"; }
stat() {
  local last=${!#} i f=$2 who
  i=$(command stat -c %i -- "$last") || return 1
  who=$(awk -v i="$i" '$1 == i { w = $2 " " $3 } END { print (w == "") ? "root root" : w }' "$OWNERS")
  f=${f//%U/${who% *}}
  f=${f//%G/${who#* }}
  command stat -c "$f" -- "$last"
}
install() {
  printf 'install %s\n' "$*" >>"$LOG"
  command mkdir -m "$3" -- "${!#}"
  owned "${!#}" "$5" "$7"
}
mkdir() { printf 'mkdir %s\n' "$*" >>"$LOG"; command mkdir "$@"; }
chmod() { printf 'chmod %s\n' "$*" >>"$LOG"; command chmod "$@"; }
chgrp() { printf 'chgrp %s\n' "$*" >>"$LOG"; owned "$3" "$(stat -c %U -- "$3")" "$2"; }
as_runtime() { "$@"; }
"#;

/// The settings of an entry `containers` whose volumes are in `dir`.
fn with_volumes(dir: &Path) -> Settings {
    let base = dir.parent().unwrap();
    Settings {
        volumes: Ok(VolumesPlace {
            dir: dir.to_owned(),
            backend: "containers".into(),
            hub: [base.join("data"), base.join("keys")],
        }),
        ..Settings::default()
    }
}

/// Runs `commands` of the set-up for the volumes in `dir`.
fn set_up_volumes(dir: &Path, prepare: &str, commands: &str) -> (bool, String) {
    let script = setup_script(&with_volumes(dir), (61184, 65519), &addresses()).unwrap();
    let prelude = format!(
        "{VOLUMES_HOST}\nV={}\n{prepare}",
        quote(dir.to_str().unwrap())
    );
    let (ok, out, _at) = run_in(&script, &prelude, &format!("{commands}\ncat \"$LOG\""));
    (ok, out)
}

/// The place of the volumes is looked at before anything is installed, and
/// the version is written after its directory is made. Mutation caught:
/// the check after the user is made.
#[test]
fn the_place_of_the_volumes_is_checked_before_anything_is_installed() {
    let script = setup();
    let main = script.split("\nmain() {").nth(1).unwrap();
    let at = |step: &str| main.find(&format!("  {step}\n")).unwrap();
    assert!(at("check_volumes_dir") < at("step_user"));
    assert!(at("step_user") < at("step_volumes"));
    assert!(at("step_volumes") < at("step_record"));
}

/// The mode of what is at `path`.
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

/// GX-27: `<volumes_dir>/podman` is root's, 0711, and the entry's directory
/// in it the runtime user's, 0700. A second run changes nothing. Mutations
/// caught: the mode, the owner, and a run that makes them anew.
#[test]
fn the_printed_set_up_makes_the_volumes_root() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().canonicalize().unwrap().join("volumes");
    std::fs::create_dir(&dir).unwrap();
    let (ok, out) = set_up_volumes(
        &dir,
        "",
        "check_volumes_dir; step_volumes; echo again; check_volumes_dir; step_volumes",
    );
    assert!(ok, "{out}");
    let changes: Vec<&str> = out
        .lines()
        .filter(|l| {
            ["mkdir ", "install ", "chmod ", "chgrp "]
                .iter()
                .any(|c| l.starts_with(c))
        })
        .collect();
    assert_eq!(
        changes,
        [
            format!("mkdir -m 0711 -- {}/podman", dir.display()).as_str(),
            "install -d -m 0700 -o openseat-runtime -g openseat-runtime -- ./containers",
        ],
        "{out}"
    );
    assert_eq!(
        out.matches("step 13: the volumes of this backend in")
            .count(),
        2,
        "{out}"
    );
    assert_eq!(mode_of(&dir.join("podman")), 0o711);
    assert_eq!(mode_of(&dir.join("podman/containers")), 0o700);

    // A mode or a group that someone changed is put back; volumes stay.
    std::fs::create_dir(dir.join("podman/containers/one")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [("podman", 0o700), ("podman/containers", 0o755)] {
        std::fs::set_permissions(dir.join(path), std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let (ok, out) = set_up_volumes(
        &dir,
        "owned \"$V/podman/containers\" openseat-runtime users",
        "step_volumes; step_volumes",
    );
    assert!(ok, "{out}");
    assert_eq!(mode_of(&dir.join("podman")), 0o711);
    assert_eq!(mode_of(&dir.join("podman/containers")), 0o700);
    assert_eq!(out.matches("\nchmod ").count(), 2, "{out}");
    assert_eq!(out.matches("\nchgrp ").count(), 1, "{out}");
    assert!(dir.join("podman/containers/one").is_dir());
}

/// Before the set-up changes anything, and again where root works in a
/// directory of the Hub's user: what is not the operator's own directory
/// for volumes is refused, and nothing is made or given away. Mutations
/// caught: each refusal removed.
#[test]
fn a_place_for_volumes_that_is_not_right_is_refused() {
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let dir = base.join("volumes");
    let refused = |dir: &Path, prepare: &str, command: &str, why: &str| {
        let (ok, out) = set_up_volumes(dir, prepare, &format!("{command}; echo went on"));
        assert!(!ok && !out.contains("went on"), "{why}: {out}");
        assert!(out.contains(why), "{why}: {out}");
        assert!(!out.contains("install -d -m 0700"), "{why}: {out}");
    };
    // Not there: never made, as its file system may not be mounted.
    refused(&dir, "", "check_volumes_dir", "is not there");
    assert!(!dir.exists());
    std::fs::write(&dir, "").unwrap();
    refused(&dir, "", "check_volumes_dir", "is not a directory");
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    // By a link: itself, and to the data and the key directories.
    let link = base.join("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    refused(&link, "", "check_volumes_dir", "leads through a link");
    std::fs::create_dir(dir.join("hub")).unwrap();
    for own in ["data", "keys"] {
        let at = base.join(own);
        std::os::unix::fs::symlink(&dir, &at).unwrap();
        refused(&dir, "", "check_volumes_dir", "in the Hub's own directory");
        std::fs::remove_file(&at).unwrap();
        std::os::unix::fs::symlink(dir.join("podman/containers/hub"), &at).unwrap();
        refused(
            &dir,
            "",
            "check_volumes_dir",
            "in the directory for volumes",
        );
        std::fs::remove_file(&at).unwrap();
        // Beside it, or with a name that only begins alike: accepted.
        std::fs::create_dir(base.join("volumes-of-the-hub")).unwrap();
        std::os::unix::fs::symlink(base.join("volumes-of-the-hub"), &at).unwrap();
        let (ok, out) = set_up_volumes(&dir, "", "check_volumes_dir");
        assert!(ok, "{out}");
        std::fs::remove_file(&at).unwrap();
        std::fs::remove_dir(base.join("volumes-of-the-hub")).unwrap();
    }

    // `podman` in it: a link to a directory of root's, a file, another's,
    // or open to a group or to all.
    let podman = dir.join("podman");
    let elsewhere = base.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &podman).unwrap();
    refused(&dir, "", "step_volumes", "or a link leads to it");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    std::fs::remove_file(&podman).unwrap();
    std::fs::write(&podman, "").unwrap();
    refused(&dir, "", "step_volumes", "is not a directory");
    std::fs::remove_file(&podman).unwrap();
    std::fs::create_dir(&podman).unwrap();
    refused(
        &dir,
        "owned \"$V/podman\" openseat openseat",
        "step_volumes",
        "must be root's",
    );
    use std::os::unix::fs::PermissionsExt;
    for mode in [0o775, 0o757] {
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(mode)).unwrap();
        refused(&dir, "", "step_volumes", "writable by root alone");
    }
    std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o711)).unwrap();

    // The entry's directory: a link, a file, another user's.
    let root = podman.join("containers");
    std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
    refused(&dir, "", "step_volumes", "is a symbolic link");
    std::fs::remove_file(&root).unwrap();
    std::fs::create_dir(&root).unwrap();
    refused(
        &dir,
        "owned \"$V/podman/containers\" UNKNOWN UNKNOWN",
        "step_volumes",
        "an earlier runtime user",
    );
    assert_eq!(mode_of(&elsewhere), mode_of(&dir));

    // The runtime user cannot reach it.
    let (ok, out) = set_up_volumes(
        &dir,
        "owned \"$V/podman/containers\" openseat-runtime openseat-runtime\nas_runtime() { return 1; }",
        "step_volumes; echo went on",
    );
    assert!(!ok && out.contains("let others pass"), "{out}");
}

/// DL-19: without a place for volumes the set-up says so once and does all
/// the rest, its record included.
#[test]
fn a_set_up_without_a_place_for_volumes_says_so_and_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    let entry = "[[backends]]\nname = \"containers\"\nkind = \"podman\"\ndefault = true\n";
    std::fs::write(&path, entry).unwrap();
    let script = print_setup(&path, Script::Setup, None).unwrap();
    assert!(script.contains("VOLUMES_DIR=''"), "{script}");
    let (ok, out, _at) = run_in(&script, "", "check_volumes_dir; step_volumes; echo went on");
    assert!(ok && out.contains("went on"), "{out}");
    assert_eq!(out.matches("WARNING").count(), 1, "{out}");
    assert!(
        out.contains("storage.volumes_dir") && out.contains(openseat_types::podman::PRINT_SETUP),
        "{out}"
    );
    // The set-up of a configuration without the entry has no name for it.
    let (ok, out, _at) = run_in(&setup(), "", "check_volumes_dir; step_volumes");
    assert!(ok && out.contains("no backend of kind podman"), "{out}");

    // With one, its name and the directories come from the configuration.
    let volumes = dir.path().canonicalize().unwrap().join("volumes");
    let storage = format!("[storage]\nvolumes_dir = \"{}\"\n", volumes.display());
    std::fs::write(&path, format!("{storage}{entry}")).unwrap();
    for script in [Script::Setup, Script::Undo] {
        let script = print_setup(&path, script, None).unwrap();
        assert!(
            script.contains(&format!("VOLUMES_DIR='{}'", volumes.display())),
            "{script}"
        );
        assert!(script.contains("VOLUMES_BACKEND='containers'"), "{script}");
    }
    let script = print_setup(&path, Script::Setup, None).unwrap();
    assert!(script.contains("VOLUMES_NOT_DATA='/var/lib/openseat'"));
    assert!(script.contains("VOLUMES_NOT_KEYS='/etc/openseat/keys'"));
    assert!(script.contains("GROUPS_FIRST=''"), "{script}");
    // The groups of the other kind's volumes, for the subordinate range.
    let groups = "[isolation]\nvolume_gids = [70000, 70999]\n";
    std::fs::write(&path, format!("{groups}{storage}{entry}")).unwrap();
    let script = print_setup(&path, Script::Setup, None).unwrap();
    assert!(
        script.contains("GROUPS_FIRST='70000'") && script.contains("GROUPS_LAST='70999'"),
        "{script}"
    );
    // In the data directory by a link, seen when it is printed.
    std::os::unix::fs::symlink(&volumes, dir.path().join("data")).unwrap();
    std::fs::create_dir(&volumes).unwrap();
    std::fs::write(
        &path,
        format!(
            "[server]\ndata_dir = \"{}\"\n{storage}{entry}",
            dir.path().join("data").display()
        ),
    )
    .unwrap();
    let script = print_setup(&path, Script::Setup, None).unwrap();
    assert!(script.contains("VOLUMES_DIR=''"), "{script}");
    assert!(script.contains("is not for them"), "{script}");
}

/// Over version 1, with containers that run: Podman's configuration is byte
/// for byte the one of version 1, so its API service is not stopped and no
/// container differs from its plan; the units and the directories of
/// version 1 are the same, and only the record is new. Mutation caught: the
/// canary following the version.
#[test]
fn the_set_up_over_version_1_changes_the_record_alone() {
    let script = setup();
    let mut digests = Vec::new();
    for (start, end) in [
        ("write_file \"$CONTAINERS_CONF\" 0644 <<EOF\n", "\nEOF\n"),
        ("write_file \"$TMPFILES_FILE\" 0644 <<'EOF'\n", "\nEOF\n"),
        ("\nrun_root_unit() {\n", "\n}\n"),
        ("write_file \"$dir/openseat.conf\" 0644 <<EOF\n", "\nEOF\n"),
        ("podman.socket.d openseat.conf <<EOF\n", "\nEOF\n"),
        ("podman.service.d openseat.conf <<EOF\n", "\nEOF\n"),
        ("openseat-network.conf\" 0644 <<EOF\n", "\nEOF\n"),
        ("\nSETUP_MARK=", "\n"),
        ("\nRUN_ROOT_OPTIONS=", "\n"),
        ("\nRUN_ROOT_QUOTA=", "\n"),
        ("\nPODMAN_SERVICE=", "\n"),
        ("\nADDRESS_DENY=", "\n"),
        ("\nCONF_CANARY_KEY=", "\n"),
        ("\nCONF_CANARY_VALUE=", "\n"),
    ] {
        let text = script
            .split(start)
            .nth(1)
            .and_then(|rest| rest.split(end).next())
            .unwrap_or_else(|| panic!("{start}"));
        digests.push(digest(text));
    }
    assert_eq!(digests, OF_VERSION_1);
    assert!(script.contains("\nSETUP_VERSION='2'\n"));
}

/// The first eight digits of SHA-256.
fn digest(text: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(text.as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What version 1 of the set-up wrote, before version 2 was made.
const OF_VERSION_1: [&str; 14] = [
    "375ba697", "8577df3d", "86b0975b", "9fa3c7c2", "cea3bcaa", "cb049d3b", "9e9c98dd", "fe426ed0",
    "a5f01fda", "98a86dc9", "a9c2d47b", "90e7919a", "b4c0af6a", "9a7622b2",
];

/// The undo removes the directory of the volumes only while it is empty,
/// and follows no link to another. Mutations caught: `rm -rf`; the check of
/// the place left out.
#[test]
fn the_undo_leaves_volumes() {
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let dir = base.join("volumes");
    let root = dir.join("podman/containers");
    let script = undo_script(&with_volumes(&dir)).unwrap();
    let main = script.split("\nmain() {").nth(1).unwrap();
    assert_eq!(main.matches("  remove_volumes_dir\n").count(), 1);
    let undo = || {
        let (ok, out, _at) = run_in(&script, "", "remove_volumes_dir; echo done");
        assert!(ok && out.contains("done"), "{out}");
        out
    };
    // Nothing there, not even the directory of volumes.
    undo();
    std::fs::create_dir_all(root.join("one")).unwrap();
    let out = undo();
    assert!(out.contains("it holds the volumes of galaxies"), "{out}");
    assert!(root.join("one").is_dir());
    std::fs::remove_dir(root.join("one")).unwrap();
    std::fs::create_dir(dir.join("podman/other")).unwrap();
    undo();
    assert!(!root.exists() && dir.join("podman/other").is_dir());
    std::fs::remove_dir(dir.join("podman/other")).unwrap();
    std::fs::create_dir(&root).unwrap();
    undo();
    assert!(!dir.join("podman").exists() && dir.is_dir());
    // `podman` leads elsewhere.
    let elsewhere = base.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("containers")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.join("podman")).unwrap();
    undo();
    assert!(elsewhere.join("containers").is_dir());
}
