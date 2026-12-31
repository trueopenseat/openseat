//! The units of an Elixir build's two phases (Elixir design, §5): their
//! commands, their variables and their network. The rest of the sandbox is
//! every build's; see `unit::build`.
//!
//! *   **Fetch**: `openseat-mix fetch` under the build's relay. No code of
//!     the project or of a package runs here, so neither Elixir nor Erlang
//!     is started, and the operator's toolchain is not mounted.
//! *   **Compile**: Mix, and `openseat-mix finish` last. It has no relay and
//!     no proxy, but a loopback of its own, which Mix needs for its lock and
//!     its messages (EL-26).
//!
//! Every variable is the helper's: a request has no field for one. The
//! project's own code runs in the compile phase and can change what it
//! likes for the programs it starts itself, but not for the next command.

use crate::unit::{
    ANY_V4, ANY_V6, BuildParams, Checked, Exec, Host, LOOPBACK_V4, Property, Value,
    checked_program, families, path_text, prop, watched,
};
use crate::watch::Kind;
use openseat_types::helper_protocol::{BuildPhase, ELIXIR_FETCH_PATH, ElixirStart};
use std::path::PathBuf;

/// What an Elixir build unit needs besides the common parts: the checked
/// request, the three directories of the operator's toolchain, and the disk
/// limit of `[builds.elixir]`.
#[derive(Clone, Debug)]
pub struct ElixirUnit<'a> {
    pub start: &'a ElixirStart,
    pub elixir: Checked<'a>,
    pub erlang: Checked<'a>,
    pub mix_home: Checked<'a>,
    /// The most the build may write to its two directories.
    pub disk_bytes: u64,
}

impl ElixirUnit<'_> {
    pub(crate) fn compiles(&self) -> bool {
        self.start.phase == BuildPhase::Compile
    }

    pub(crate) fn toolchain(&self) -> [Checked<'_>; 3] {
        [self.elixir, self.erlang, self.mix_home]
    }
}

/// The program that fetches the packages and names the release: it is
/// installed beside this one, `/usr/lib/openseat/openseat-mix` (EL-23).
pub(crate) fn mix_program(host: &Host) -> PathBuf {
    host.launcher.with_file_name("openseat-mix")
}

/// The one command of the fetch phase, which the caller puts under the relay.
pub(crate) fn fetch_command(host: &Host, p: &BuildParams<'_>, unit: &ElixirUnit<'_>) -> Exec {
    let mut argv = vec![path_text(&host.launcher)];
    argv.extend(watched(
        p,
        Kind::ElixirFetch,
        unit.disk_bytes,
        vec![
            path_text(&mix_program(host)),
            "fetch".to_owned(),
            path_text(&p.build_dir.path.join("fetch.json")),
            path_text(&p.build_dir.path.join("project")),
        ],
    ));
    Exec {
        path: path_text(&host.launcher),
        argv,
        flags: vec!["no-env-expand".to_owned()],
    }
}

/// The commands of the compile phase, each with its number, which the unit's
/// status names when it fails (`BuildPhase::Compile`). systemd starts one
/// after the other, and none after one that failed.
pub(crate) fn compile_commands(
    host: &Host,
    p: &BuildParams<'_>,
    unit: &ElixirUnit<'_>,
) -> Vec<Exec> {
    let environment = path_text(p.environment.path);
    let mix = |args: &[&str]| {
        let mut argv = vec![path_text(p.interpreter), "-S".to_owned(), "mix".to_owned()];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        argv
    };
    let mut commands = vec![
        (1, mix(&["deps.compile"])),
        (2, mix(&["compile", "--no-deps-check"])),
    ];
    if let Some(task) = &unit.start.assets {
        commands.push((
            3,
            mix(&["do", "deps.loadpaths", "--no-deps-check", "+", task]),
        ));
    }
    let mut release = vec!["release"];
    release.extend(unit.start.release.as_deref());
    release.extend(["--no-deps-check", "--path", &environment]);
    commands.push((4, mix(&release)));
    // Whatever Mix left running is ended before this one starts
    // (`watch::end_what_is_left`): the project's code cannot change what is
    // there while it looks.
    commands.push((
        5,
        vec![
            path_text(&mix_program(host)),
            "finish".to_owned(),
            environment.clone(),
        ],
    ));
    let mut checked = vec![p.build_dir, p.environment];
    checked.extend(unit.toolchain());
    commands
        .into_iter()
        .map(|(number, command)| Exec {
            path: path_text(&host.launcher),
            argv: checked_program(
                host,
                &checked,
                watched(p, Kind::Elixir(number), unit.disk_bytes, command),
            ),
            flags: vec!["no-env-expand".to_owned()],
        })
        .collect()
}

/// The variables of a phase, but the proxy's.
pub(crate) fn environment(p: &BuildParams<'_>, unit: &ElixirUnit<'_>) -> Vec<String> {
    let dir = |name: &str| path_text(&p.build_dir.path.join(name));
    let mut env = vec![
        format!("HOME={}", dir("home")),
        format!("TMPDIR={}", dir("tmp")),
        "LANG=C.UTF-8".to_owned(),
    ];
    if unit.compiles() {
        env.extend([
            format!(
                "PATH={}:{}:/usr/bin:/bin",
                path_text(&unit.elixir.path.join("bin")),
                path_text(&unit.erlang.path.join("bin"))
            ),
            "MIX_ENV=prod".to_owned(),
            format!("MIX_HOME={}", path_text(unit.mix_home.path)),
            format!("HEX_HOME={}", dir("hex")),
            "HEX_OFFLINE=1".to_owned(),
        ]);
    } else {
        env.push(format!("PATH={ELIXIR_FETCH_PATH}"));
    }
    env
}

/// The variables that could change what the commands start or read. systemd
/// removes them whatever its manager holds (`DefaultEnvironment=`,
/// `systemctl set-environment`), which is the only other place a unit's
/// variables come from. It takes names, not patterns. What the phase sets
/// itself is not among them.
pub(crate) fn unset(set: &[String]) -> Vec<String> {
    let mut names: Vec<String> = [
        // The loader, the shell of Elixir's own script, and `git`.
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "LD_AUDIT",
        "ENV",
        "BASH_ENV",
        "GIT_EXEC_PATH",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        // Erlang.
        "ERL_FLAGS",
        "ERL_AFLAGS",
        "ERL_ZFLAGS",
        "ERL_LIBS",
        "ERL_INETRC",
        "ERL_COMPILER_OPTIONS",
        "ERL_ROOTDIR",
        "ERL_CRASH_DUMP",
        "ERL_EPMD_ADDRESS",
        "ERL_EPMD_PORT",
        "ESCRIPT_NAME",
        // Elixir and Mix.
        "ELIXIR_ERL_OPTIONS",
        "ELIXIR_CLI_DRY_RUN",
        "MIX_ARCHIVES",
        "MIX_BUILD_PATH",
        "MIX_BUILD_ROOT",
        "MIX_DEBUG",
        "MIX_DEPS_PATH",
        "MIX_ENV",
        "MIX_EXS",
        "MIX_HOME",
        "MIX_INSTALL_DIR",
        "MIX_OS_CONCURRENCY_LOCK",
        "MIX_OS_DEPS_COMPILE_PARTITION_COUNT",
        "MIX_PATH",
        "MIX_PROFILE",
        "MIX_QUIET",
        "MIX_REBAR3",
        "MIX_TARGET",
        "MIX_XDG",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        // Hex and Rebar.
        "HEX_API_KEY",
        "HEX_API_URL",
        "HEX_CACERTS_PATH",
        "HEX_HOME",
        "HEX_MIRROR",
        "HEX_MIRROR_URL",
        "HEX_OFFLINE",
        "HEX_REPOS_KEY",
        "HEX_TRUSTED_MIRROR",
        "HEX_TRUSTED_MIRROR_URL",
        "HEX_UNSAFE_HTTPS",
        "HEX_UNSAFE_REGISTRY",
        "REBAR_CONFIG",
        "REBAR_PROFILE",
        // The proxy, of which the compile phase has none.
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    // Each release of Erlang reads one with its own number.
    names.extend((24..=40).map(|otp| format!("ERL_OTP{otp}_FLAGS")));
    names.retain(|name| {
        !set.iter()
            .any(|set| set.split('=').next() == Some(name.as_str()))
    });
    names
}

/// The network of the compile phase: an empty namespace of the unit's own
/// with its loopback (EL-26). Mix opens TCP sockets on `127.0.0.1`, and
/// without the two rules below it does not compile. Nothing outside the unit
/// can be reached: the namespace has no other interface, and the address
/// rules say the same once more.
pub(crate) fn compile_network() -> Vec<Property> {
    vec![
        prop("PrivateNetwork", Value::Bool(true)),
        families(&["AF_UNIX", "AF_INET"]),
        prop("IPAddressDeny", Value::Nets(vec![ANY_V4, ANY_V6])),
        prop("IPAddressAllow", Value::Nets(vec![LOOPBACK_V4])),
    ]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::unit::tests::{
        after_relay, binds, build_params, dir, environment_of, exec_of, families_of, host,
        plan_step,
    };
    use crate::unit::{Unit, build};
    use openseat_types::helper_protocol::Procedure;
    use std::path::Path;

    const ELIXIR: &str = "/opt/elixir/1.18.4";
    const ERLANG: &str = "/opt/erlang/27.3.4";
    const MIX: &str = "/opt/elixir/mix-1.18";
    const HELPER: &str = "/usr/lib/openseat/openseat-helper";
    const DISK: &str = "10737418240";

    fn start(phase: BuildPhase) -> ElixirStart {
        ElixirStart {
            phase,
            elixir_dir: ELIXIR.into(),
            erlang_dir: ERLANG.into(),
            mix_home: MIX.into(),
            release: None,
            assets: None,
        }
    }

    fn try_unit<'a>(
        start: &'a ElixirStart,
        change: impl FnOnce(&mut BuildParams<'a>),
    ) -> Result<Unit, String> {
        let mut params = build_params(Procedure::ElixirMix, None);
        params.interpreter = Path::new("/opt/elixir/1.18.4/bin/elixir");
        params.uv = Path::new("/opt/uv/uv");
        if start.phase == BuildPhase::Compile {
            params.proxy_socket = None;
            params.proxy_dir = None;
        }
        params.elixir = Some(ElixirUnit {
            start,
            elixir: dir(ELIXIR, 2049, 51),
            erlang: dir(ERLANG, 2049, 52),
            mix_home: dir(MIX, 2049, 53),
            disk_bytes: 10 << 30,
        });
        change(&mut params);
        build(&host(), &params)
    }

    /// For the tests of what every unit has in common.
    pub(crate) fn both_phases() -> [Unit; 2] {
        [BuildPhase::Fetch, BuildPhase::Compile].map(|phase| unit(&start(phase)))
    }

    fn unit(start: &ElixirStart) -> Unit {
        try_unit(start, |_| {}).unwrap()
    }

    fn unset_of(unit: &Unit) -> Vec<String> {
        match unit.get("UnsetEnvironment") {
            Some(Value::List(names)) => names.clone(),
            other => panic!("{other:?}"),
        }
    }

    /// What of a request could be meant to change the fixed commands.
    const DANGEROUS: [&str; 14] = [
        "ERL_FLAGS",
        "ERL_AFLAGS",
        "ERL_ZFLAGS",
        "ERL_OTP27_FLAGS",
        "ERL_LIBS",
        "ERL_INETRC",
        "ELIXIR_ERL_OPTIONS",
        "MIX_EXS",
        "MIX_ARCHIVES",
        "MIX_PATH",
        "MIX_REBAR3",
        "HEX_API_KEY",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
    ];

    #[test]
    fn the_fetch_unit_starts_only_the_relay_and_openseat_mix() {
        let unit = unit(&start(BuildPhase::Fetch));
        let commands = exec_of(&unit);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].path, HELPER);
        assert_eq!(commands[0].flags, ["no-env-expand"]);
        assert_eq!(
            after_relay(&commands[0]).argv,
            [
                HELPER,
                "relay",
                "3128",
                "/run/openseat/b/018f2b7e-0000-7000-8000-000000000001/p",
                "--",
                HELPER,
                "watch-disk",
                "elixir-fetch",
                DISK,
                "/data/builds/b",
                "/data/envs/k",
                "--",
                "/usr/lib/openseat/openseat-mix",
                "fetch",
                "/data/builds/b/fetch.json",
                "/data/builds/b/project",
            ]
        );
        // The toolchain is nowhere in the unit, in no property.
        let text = format!("{:?}", unit.properties);
        for path in [ELIXIR, ERLANG, MIX, "/opt/uv/uv"] {
            assert!(!text.contains(path), "{path}");
        }
        let proxy = "http://127.0.0.1:3128";
        assert_eq!(
            environment_of(&unit),
            [
                "HOME=/data/builds/b/home".to_owned(),
                "TMPDIR=/data/builds/b/tmp".to_owned(),
                "LANG=C.UTF-8".to_owned(),
                "PATH=/usr/bin:/bin".to_owned(),
                format!("HTTPS_PROXY={proxy}"),
                format!("https_proxy={proxy}"),
                format!("HTTP_PROXY={proxy}"),
                format!("http_proxy={proxy}"),
                format!("ALL_PROXY={proxy}"),
                "NO_PROXY=".to_owned(),
                "no_proxy=".to_owned(),
            ]
        );
        let unset = unset_of(&unit);
        for name in DANGEROUS.iter().chain(&["MIX_ENV", "MIX_HOME", "HEX_HOME"]) {
            assert!(unset.iter().any(|n| n == name), "{name}");
        }
        assert_eq!(families_of(&unit), ["AF_UNIX", "AF_INET", "AF_INET6"]);
        assert_eq!(
            unit.get("WorkingDirectory"),
            Some(&Value::Str("/data/builds/b/home".into()))
        );
    }

    /// The argument lists behind the check of the directories.
    fn commands_of(unit: &Unit) -> Vec<Vec<String>> {
        exec_of(unit)
            .iter()
            .map(|command| {
                assert_eq!(command.path, HELPER);
                assert_eq!(command.flags, ["no-env-expand"]);
                assert_eq!(
                    command.argv[1..8],
                    [
                        "mounted",
                        "2049:21:/data/builds/b",
                        "2049:22:/data/envs/k",
                        "2049:51:/opt/elixir/1.18.4",
                        "2049:52:/opt/erlang/27.3.4",
                        "2049:53:/opt/elixir/mix-1.18",
                        "--",
                    ]
                );
                command.argv[8..].to_vec()
            })
            .collect()
    }

    fn expected(commands: &[(&str, &[&str])]) -> Vec<Vec<String>> {
        let watched = |kind| {
            [
                "watch-disk",
                kind,
                DISK,
                "/data/builds/b",
                "/data/envs/k",
                "--",
            ]
        };
        commands
            .iter()
            .map(|(kind, command)| {
                let argv = watched(*kind).into_iter().chain(command.iter().copied());
                argv.map(str::to_owned).collect()
            })
            .collect()
    }

    const PROGRAM: &str = "/opt/elixir/1.18.4/bin/elixir";

    #[test]
    fn the_compile_unit_runs_mix_step_by_step_and_openseat_mix_last() {
        let finish = ["/usr/lib/openseat/openseat-mix", "finish", "/data/envs/k"];
        let plain = unit(&start(BuildPhase::Compile));
        assert_eq!(
            commands_of(&plain),
            expected(&[
                ("elixir-1", &[PROGRAM, "-S", "mix", "deps.compile"]),
                (
                    "elixir-2",
                    &[PROGRAM, "-S", "mix", "compile", "--no-deps-check"]
                ),
                (
                    "elixir-4",
                    &[
                        PROGRAM,
                        "-S",
                        "mix",
                        "release",
                        "--no-deps-check",
                        "--path",
                        "/data/envs/k",
                    ]
                ),
                ("elixir-5", &finish),
            ])
        );
        let chosen = unit(&ElixirStart {
            release: Some("web".into()),
            assets: Some("assets.deploy".into()),
            ..start(BuildPhase::Compile)
        });
        assert_eq!(
            commands_of(&chosen)[2..],
            expected(&[
                (
                    "elixir-3",
                    &[
                        PROGRAM,
                        "-S",
                        "mix",
                        "do",
                        "deps.loadpaths",
                        "--no-deps-check",
                        "+",
                        "assets.deploy",
                    ]
                ),
                (
                    "elixir-4",
                    &[
                        PROGRAM,
                        "-S",
                        "mix",
                        "release",
                        "web",
                        "--no-deps-check",
                        "--path",
                        "/data/envs/k",
                    ]
                ),
                ("elixir-5", &finish),
            ])
        );
        assert_eq!(
            environment_of(&plain),
            [
                "HOME=/data/builds/b/home",
                "TMPDIR=/data/builds/b/tmp",
                "LANG=C.UTF-8",
                "PATH=/opt/elixir/1.18.4/bin:/opt/erlang/27.3.4/bin:/usr/bin:/bin",
                "MIX_ENV=prod",
                "MIX_HOME=/opt/elixir/mix-1.18",
                "HEX_HOME=/data/builds/b/hex",
                "HEX_OFFLINE=1",
            ]
        );
        assert_eq!(
            plain.get("WorkingDirectory"),
            Some(&Value::Str("/data/builds/b/project".into()))
        );
        // The toolchain is read-only, whole and nowhere writable.
        assert_eq!(
            binds(&plain, "BindPaths"),
            ["/data/builds/b", "/data/envs/k"]
        );
        let read_only = binds(&plain, "BindReadOnlyPaths");
        for path in [ELIXIR, ERLANG, MIX] {
            assert!(read_only.iter().any(|p| p == path), "{path}");
        }
        assert!(!read_only.iter().any(|p| p == "/opt/uv/uv"));
    }

    /// EL-26, and what it leaves as it was: `unit.rs` pins the network of
    /// Rust's compile unit in `the_compile_unit_has_no_network_no_relay_and_no_proxy`.
    #[test]
    fn the_compile_unit_has_no_relay_no_proxy_and_only_its_own_loopback() {
        let start = start(BuildPhase::Compile);
        // Even where a proxy is at hand.
        let unit = try_unit(&start, |params| {
            let with = build_params(Procedure::ElixirMix, None);
            params.proxy_socket = with.proxy_socket;
            params.proxy_dir = with.proxy_dir;
        })
        .unwrap();
        assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
        assert!(unit.get("NetworkNamespacePath").is_none());
        assert_eq!(families_of(&unit), ["AF_UNIX", "AF_INET"]);
        assert_eq!(
            unit.get("IPAddressDeny"),
            Some(&Value::Nets(vec![ANY_V4, ANY_V6]))
        );
        assert_eq!(
            unit.get("IPAddressAllow"),
            Some(&Value::Nets(vec![LOOPBACK_V4]))
        );
        for property in &unit.properties {
            if property.name != "UnsetEnvironment" {
                let text = format!("{property:?}").to_lowercase();
                for word in ["relay", "proxy", "/run/openseat", "3128"] {
                    assert!(!text.contains(word), "{text}");
                }
            }
        }
        let unset = unset_of(&unit);
        for name in DANGEROUS
            .iter()
            .chain(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY"])
        {
            assert!(unset.iter().any(|n| n == name), "{name}");
        }
        // Nothing the unit sets itself is removed again.
        for set in environment_of(&unit) {
            let name = set.split('=').next().unwrap();
            assert!(!unset.iter().any(|n| n == name), "{name}");
        }
    }

    #[test]
    fn an_elixir_of_a_distribution_is_shown_by_name_beneath_usr() {
        let start = ElixirStart {
            elixir_dir: "/usr/lib/elixir".into(),
            erlang_dir: "/usr/lib/erlang".into(),
            ..start(BuildPhase::Compile)
        };
        let unit = try_unit(&start, |params| {
            params.interpreter = Path::new("/usr/lib/elixir/bin/elixir");
            let elixir = params.elixir.as_mut().unwrap();
            elixir.elixir = dir("/usr/lib/elixir", 2049, 51);
            elixir.erlang = dir("/usr/lib/erlang", 2049, 52);
        })
        .unwrap();
        let read_only = binds(&unit, "BindReadOnlyPaths");
        for path in ["/usr", "/usr/lib/elixir", "/usr/lib/erlang", MIX] {
            assert_eq!(read_only.iter().filter(|p| *p == path).count(), 1, "{path}");
        }
    }

    #[test]
    fn the_helper_refuses_names_that_are_not_mix_names() {
        for name in ["--eval", "a b", "A", "a\n", ""] {
            for start in [
                ElixirStart {
                    release: Some(name.into()),
                    ..start(BuildPhase::Compile)
                },
                ElixirStart {
                    assets: Some(name.into()),
                    ..start(BuildPhase::Compile)
                },
            ] {
                assert!(try_unit(&start, |_| {}).is_err(), "{name:?}");
            }
        }
    }

    #[test]
    fn an_elixir_unit_is_made_only_as_the_request_says() {
        let compile = start(BuildPhase::Compile);
        let steps = [plan_step(&["/usr/bin/true"], &[])];
        let fetch = start(BuildPhase::Fetch);
        for made in [
            // Another toolchain than the request's.
            try_unit(&compile, |p| {
                p.elixir.as_mut().unwrap().mix_home = dir("/opt/other/mix", 2049, 53);
            }),
            try_unit(&compile, |p| p.interpreter = Path::new("/usr/bin/elixir")),
            try_unit(&compile, |p| {
                p.steps = &steps;
                p.bundle = Some(dir("/data/bundles/s/b", 2049, 24));
            }),
            try_unit(&compile, |p| p.procedure = Procedure::PythonUvLock),
            try_unit(&compile, |p| p.elixir = None),
            // A fetch without a proxy.
            try_unit(&fetch, |p| p.proxy_socket = None),
        ] {
            assert!(made.is_err());
        }
    }
}
