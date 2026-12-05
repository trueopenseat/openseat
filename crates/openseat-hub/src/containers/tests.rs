//! Tests of the printed scripts. They run `bash`: the syntax of each
//! script, the subordinate range rule on files of the test's, and the
//! set-up and the undo with every command that touches the host replaced
//! by a function that writes down what it would make or remove.

use super::*;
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

#[test]
fn the_recovery_is_c98s_text_exactly() {
    assert_eq!(
        recover(),
        "systemd-run --quiet --wait --pipe --uid=openseat-runtime \
         -p Environment=XDG_RUNTIME_DIR=/run/user/990 \
         -p Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/990/bus \
         -p WorkingDirectory=/ /usr/bin/podman system migrate </dev/null\n"
    );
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
        "Environment=CONTAINERS_CONF=$CONTAINERS_CONF",
        "write_file \"$CONTAINERS_CONF\" 0644",
    ] {
        assert_eq!(script.matches(step).count(), 1, "{step}");
    }
    let main = script.split("\nmain() {").nth(1).unwrap();
    for call in [
        "step_user",
        "step_subids",
        "step_delegate",
        "step_network",
        "step_trees",
        "step_linger",
        "step_environment",
        "step_containers_conf",
        "step_socket",
        "step_record",
    ] {
        assert_eq!(main.matches(&format!("  {call}\n")).count(), 1, "{call}");
    }
    // No group for the socket (A7), and the user not in the Hub's group.
    assert!(!script.contains("SocketGroup"));
}

#[test]
fn the_tmpfiles_file_has_exactly_the_lines_of_tree_modes() {
    let script = setup();
    let lines: Vec<&str> = script.lines().filter(|l| l.starts_with("d /")).collect();
    let expected = [
        "d /run/openseat-podman 0750 openseat-runtime openseat -",
        "d /var/lib/openseat-podman 0711 root root -",
        "d /var/lib/openseat-podman/data 0700 openseat-runtime openseat-runtime -",
        "d /var/lib/openseat-podman/transfer 2730 openseat openseat-runtime -",
        "d /var/lib/openseat-podman/logs 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr/i 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr/h 0710 openseat openseat-runtime -",
        "d /run/openseat-ctr/b 0710 openseat openseat-runtime -",
    ];
    assert_eq!(lines, expected);
    assert!(script.contains(
        "check_tree '/var/lib/openseat-podman/transfer' 'openseat' 'openseat-runtime' '2730'"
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
        let script = script
            .replace(SETUP_FILE, "<the record>")
            .replace(CONTAINERS_CONF, "<the configuration>");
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
        "ADDRESS_DENY='169.254.0.0/16 fe80::/10 192.0.2.10/32 198.51.100.7/32 2001:db8::5/128'"
    ));
    assert!(script.contains("ADDRESS_ALLOW='169.254.1.1/32'"));
    assert!(script.contains("ADDRESS_COUNT='3'"));
    // The set-up holds the same step, with the same values.
    assert!(setup().contains("ADDRESS_DENY='169.254.0.0/16 fe80::/10 192.0.2.10/32"));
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
}

#[test]
fn hostile_values_are_refused() {
    let with = |user: &str, socket: &str| Settings {
        socket: PathBuf::from(socket),
        runtime_user: user.to_owned(),
        accept_version: None,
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
    ] {
        let s = with(DEFAULT_RUNTIME_USER, socket);
        assert!(setup_script(&s, (61184, 65519), &[]).is_err(), "{socket:?}");
        assert!(undo_script(&s).is_err(), "{socket:?}");
    }
    let mut s = Settings::default();
    for version in ["4.9.3;id", "4.9.3 x", "", "$(id)", "5.4'"] {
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
    let s = with("podrun_2", "/run/podrun/api.sock");
    let script = setup_script(&s, (61184, 65519), &[]).unwrap();
    assert!(script.contains("RUNTIME_USER='podrun_2'"));
    assert!(script.contains("d /run/podrun 0750 podrun_2 openseat -"));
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
}

/// Runs `choose_subids` of the set-up on the files given.
fn choose(subuid: &str, subgid: &str, ids: &str, helper: (u32, u32)) -> String {
    let dir = tempfile::tempdir().unwrap();
    let script = setup_script(&Settings::default(), helper, &[]).unwrap();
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
  case "$1" in
    show) echo "169.254.0.0/16 fe80::/10" ;;
    *) : ;;
  esac
}
user_manager() {
  case "$1" in
    show-environment) echo "XDG_RUNTIME_DIR=/run/user/990" ;;
    *) : ;;
  esac
}
stat() { echo "openseat-runtime 666"; }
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
        CONTAINERS_CONF,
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
}

#[test]
fn the_scripts_need_only_the_keys_they_take() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(&path, "[isolation]\nuid_range = [70000, 70100]\n").unwrap();
    let script = print_setup(&path, Script::Setup).unwrap();
    assert!(script.contains("HELPER_FIRST='70000'"));
    assert!(script.contains("HELPER_LAST='70100'"));
    assert!(print_setup(&path, Script::Undo).is_ok());
    std::fs::write(&path, "[isolation]\nuid_range = [70100, 70000]\n").unwrap();
    assert!(print_setup(&path, Script::Setup).is_err());
    std::fs::write(&path, "unknown = 1\n").unwrap();
    assert!(print_setup(&path, Script::Setup).is_err());
    std::fs::write(&path, "[server]\ndata_dir = \"/var/lib/openseat-podman\"\n").unwrap();
    assert!(print_setup(&path, Script::Undo).is_err());
}

/// C113: the set-up's check of the one configuration file refuses each
/// way another file could be read, and a file others could change.
#[test]
fn the_check_of_the_configuration_file_names_what_is_wrong() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("etc").join("podman-containers.conf");
    std::fs::create_dir(dir.path().join("etc")).unwrap();
    std::fs::write(&conf, "x\n").unwrap();
    std::fs::write(dir.path().join("body"), body(&setup())).unwrap();
    // One case: ENV is podman.service's Environment, MGR the manager's
    // environment, FILES its EnvironmentFiles, STAT the file's owner and
    // mode, DSTAT its directory's.
    let case = |env: &str, mgr: &str, files: &str, stat: &str, dstat: &str| {
        let harness = format!(
            r#"
set -eu
. ./body
CONTAINERS_CONF={conf}
user_manager() {{
  case "$*" in
    "show --property=Environment --value podman.service") printf '%s\n' {env} ;;
    "show --property=EnvironmentFiles --value podman.service") printf '%s\n' {files} ;;
    show-environment) printf '%s\n' {mgr} ;;
    *) exit 9 ;;
  esac
}}
stat() {{
  case "$4" in
    "$CONTAINERS_CONF") echo {stat} ;;
    *) echo {dstat} ;;
  esac
}}
check_containers_conf
echo checked
"#,
            conf = quote(&conf.display().to_string()),
            env = quote(&env.replace("@", &conf.display().to_string())),
            mgr = quote(mgr),
            files = quote(files),
            stat = quote(stat),
            dstat = quote(dstat),
        );
        std::fs::write(dir.path().join("harness"), harness).unwrap();
        bash(&["harness"], dir.path())
    };
    let good = "CONTAINERS_CONF=@";
    let (ok, out) = case(good, "HOME=/x", "", "root root 644", "root 755");
    assert!(ok && out.contains("checked"), "{out}");
    for (env, mgr, files, stat, dstat, said) in [
        ("", "", "", "root root 644", "root 755", "not "),
        (
            "CONTAINERS_CONF=@ CONTAINERS_CONF=/home/x.conf",
            "",
            "",
            "root root 644",
            "root 755",
            "/home/x.conf",
        ),
        (
            "CONTAINERS_CONF=@ CONTAINERS_CONF_OVERRIDE=/x",
            "",
            "",
            "root root 644",
            "root 755",
            "CONTAINERS_CONF_OVERRIDE",
        ),
        (
            good,
            "CONTAINERS_CONF_OVERRIDE=/x",
            "",
            "root root 644",
            "root 755",
            "CONTAINERS_CONF_OVERRIDE",
        ),
        (
            good,
            "",
            "/etc/x.env",
            "root root 644",
            "root 755",
            "environment file",
        ),
        (
            good,
            "",
            "",
            "openseat-runtime root 644",
            "root 755",
            "root root 644",
        ),
        (good, "", "", "root root 664", "root 755", "root root 644"),
        (
            good,
            "",
            "",
            "root root 644",
            "root 775",
            "writable by root alone",
        ),
        (
            good,
            "",
            "",
            "root root 644",
            "openseat 755",
            "writable by root alone",
        ),
    ] {
        let (ok, out) = case(env, mgr, files, stat, dstat);
        assert!(!ok, "accepted {env} {mgr} {files} {stat} {dstat}: {out}");
        assert!(out.contains(said), "{said}: {out}");
    }
}
