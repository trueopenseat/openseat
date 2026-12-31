//! An Elixir environment: planning (EL3).
//!
//! `elixir_mix` builds the release of a Mix project from `mix.lock` with a
//! toolchain the operator lists. This file plans: the lockfile, the
//! toolchain, the asset tools, the digest of the sources and the key. The
//! build itself is not here yet.

use super::elixir_toolchain::{self, ElixirToolchain, PlacedTool};
use super::rust_cargo::{LeftOut, source_digest, walk_source};
use super::{
    CacheScope, ElixirKey, EnvBuilder, KeyInput, PROCEDURE_VERSION, environment_key, hex, mix_lock,
};
use crate::backend::{EnvKind, EnvironmentSpec, Interpreter};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BuildId, SpaceId};
use openseat_types::plan::{EnvironmentPlan, MIX_LOCKFILE, mix_options_refused};
use sha2::{Digest, Sha256};
use std::path::Path;

/// What an Elixir environment needs besides the lockfile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElixirSpec {
    pub toolchain: ElixirToolchain,
    /// The asset tools the build is given a copy of.
    pub tools: Vec<PlacedTool>,
    pub source_digest: String,
    /// The hosts the fetch phase needs, sorted.
    pub hosts: Vec<String>,
    /// The release to build. `None`: the project's only one.
    pub release: Option<String>,
    /// The Mix task that builds the assets. `None`: none is run.
    pub assets: Option<String>,
    /// The version that was asked for, by the project's settings or else by
    /// `.tool-versions`, for the log.
    pub asked: Option<String>,
}

/// What an Elixir build leaves out: what Mix downloads and compiles, which
/// the build makes itself, and the history of the project.
pub const MIX_LEFT_OUT: LeftOut = LeftOut {
    build: "an Elixir build",
    at_root: &["deps", "_build"],
    anywhere: &[".git"],
};

fn unusable(why: String) -> Error {
    Error::new(ErrorCode::RestoreInterpreterUnavailable, why)
}

impl EnvBuilder {
    /// Plans an `elixir_mix` environment: checks the options and the lockfile,
    /// chooses the toolchain, reads the sources and the tools and computes
    /// the key. The environment is private to the space. Of the toolchain,
    /// `elixir --version` runs; nothing of the bundle does.
    ///
    /// The toolchain is probed for every plan: an operator who puts a new
    /// Hex or Erlang in the same place gets a new key, also while the Hub
    /// runs.
    ///
    /// The key covers every file of the project the build copies, and what
    /// is said of the toolchain beneath. **It does not cover** these files
    /// outside the project, which a build can read as well:
    ///
    /// *   the C compiler, the headers and the libraries of the system under
    ///     `/usr`, for packages with C code. Of them the key has the C
    ///     library's version, as for Rust;
    /// *   the files of Elixir and Erlang: their versions stand for them, so
    ///     one patched in its place without a new version is not seen. Where
    ///     Erlang has no `OTP_VERSION` that is so for every version of one
    ///     major version;
    /// *   other archives beneath `mix_home` than Hex, such as `phx_new`,
    ///     which Mix loads too. The operator put them there.
    pub(super) fn plan_elixir(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
    ) -> Result<EnvironmentSpec> {
        let EnvironmentPlan::ElixirMix {
            lockfile: lockfile_name,
            elixir,
            tool_versions,
            release,
            assets,
        } = plan
        else {
            return Err(Error::new(ErrorCode::PlanScriptError, "not an Elixir plan"));
        };
        if lockfile_name != MIX_LOCKFILE {
            return Err(Error::new(
                ErrorCode::PlanLockfileMissing,
                format!(
                    "`{lockfile_name}` is not the lockfile of an Elixir project; it is `{MIX_LOCKFILE}` at the root of the bundle"
                ),
            ));
        }
        if let Some(why) = mix_options_refused(
            elixir.as_deref(),
            tool_versions.as_deref(),
            release.as_deref(),
            assets.as_deref(),
        ) {
            return Err(Error::new(ErrorCode::PlanInvalidProjectFile, why));
        }

        let lockfile = super::lockfile_in_bundle(bundle_dir, MIX_LOCKFILE)?;
        let text = super::read_lockfile(&lockfile)?;
        let lock = mix_lock::read(&text)?;
        let hosts = lock.check(&self.settings.hex_repository, &self.settings.allowed_hosts)?;

        let listed = elixir_toolchain::choose(
            elixir.as_deref(),
            tool_versions.as_deref(),
            &self.settings.elixir,
        )?;
        let toolchain = elixir_toolchain::probe(listed).map_err(|why| {
            unusable(format!(
                "the Elixir toolchain `{}` cannot be used: {why}. The operator corrects `[[interpreters.elixir]]`; `openseat-hub check` says more",
                listed.version
            ))
        })?;
        let tools = elixir_toolchain::placed(&self.settings.elixir_tools).map_err(|why| {
            unusable(format!(
                "an asset tool of Elixir cannot be used: {why}. The operator corrects `[[elixir.tools]]`; `openseat-hub check` says more"
            ))
        })?;

        let source = source_digest(&walk_source(bundle_dir, &MIX_LEFT_OUT)?);
        // As for Rust, where packages come from is a part of the key when the
        // lockfile takes some from there. Git addresses are in the lockfile.
        let repositories: Vec<String> = (!lock.hex.is_empty())
            .then(|| format!("hex {}", self.settings.hex_repository))
            .into_iter()
            .collect();
        let libc = self.platform.libc.as_ref().map_or_else(
            || "none".to_owned(),
            |l| format!("{} {}", l.name, l.version),
        );
        let placed: Vec<[&str; 3]> = tools
            .iter()
            .map(|t| [t.name.as_str(), &t.version, &t.sha256])
            .collect();
        let key = environment_key(&KeyInput {
            kind: EnvKind::ElixirMix,
            procedure_version: PROCEDURE_VERSION,
            lockfile_sha256: &hex(&Sha256::digest(text.as_bytes())),
            interpreter_version: &listed.version,
            interpreter_path: &listed.path.to_string_lossy(),
            platform: &self.platform,
            backend: &self.settings.backend,
            cache: &CacheScope::none(),
            repositories: &repositories,
            tool_version: &format!("Elixir {}", toolchain.release),
            private_space_id: Some(space_id),
            image: None,
            rust: None,
            elixir: Some(ElixirKey {
                libc: &libc,
                source: &source,
                otp: &toolchain.otp,
                erlang_path: &toolchain.erlang_dir.to_string_lossy(),
                hex: &toolchain.hex,
                rebar: &toolchain.rebar,
                tools: &placed,
                release: release.as_deref().unwrap_or(""),
                assets: assets.as_deref().unwrap_or(""),
            }),
        });
        Ok(EnvironmentSpec {
            key,
            kind: EnvKind::ElixirMix,
            lockfile,
            interpreter: Interpreter {
                version: listed.version.clone(),
                path: listed.path.clone(),
            },
            build_id: BuildId::new(),
            space_id,
            private_space_id: Some(space_id),
            steps: Vec::new(),
            bundle: Some(bundle_dir.to_path_buf()),
            image: None,
            before_replacing: None,
            taking_up: None,
            rust: None,
            prebuilt: None,
            elixir: Some(ElixirSpec {
                toolchain,
                tools,
                source_digest: source,
                hosts,
                release: release.clone(),
                assets: assets.clone(),
                asked: elixir.clone().or_else(|| tool_versions.clone()),
            }),
        })
    }
}

/// What a build of an Elixir environment says until the build exists.
pub(crate) fn not_built_yet() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "this release does not build Elixir environments yet",
    )
}

/// Elixir is not built on a backend that builds in an image (EL-20). Said at
/// plan, so nothing is made first.
pub fn elixir_refused(kind: &str) -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        format!(
            "Elixir content is not built on a `{kind}` backend in this release. Deploy it on a \
             `systemd` or `process` backend"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::LogSink;
    use crate::env::elixir_toolchain::tests::fake_toolchain;
    use crate::env::{BuildJob, BuildOutcome, BuildRunner, BuildSettings, Libc, Platform};
    use openseat_types::config::{ElixirTool, ElixirToolName};
    use openseat_types::paths::Layout;
    use std::path::PathBuf;

    const SPACE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a70";
    const SUM: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn space() -> SpaceId {
        SPACE.parse().unwrap()
    }

    fn lock(git: bool) -> String {
        let mut text = format!(
            "%{{\n  \"jason\": {{:hex, :jason, \"1.4.4\", \"{SUM}\", [:mix], [], \"hexpm\", \"{SUM}\"}},\n"
        );
        if git {
            text.push_str(&format!(
                "  \"icons\": {{:git, \"https://git.example/icons.git\", \"{}\", []}},\n",
                "a".repeat(40)
            ));
        }
        text + "}\n"
    }

    fn put(root: &Path, path: &str, text: &str) {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn bundle(dir: &Path) -> PathBuf {
        let root = dir.join("bundle");
        put(&root, "mix.exs", "defmodule A.MixProject do\nend\n");
        put(&root, "mix.lock", &lock(false));
        put(&root, "lib/a.ex", "defmodule A do\nend\n");
        root
    }

    fn plan() -> EnvironmentPlan {
        EnvironmentPlan::ElixirMix {
            lockfile: "mix.lock".into(),
            elixir: None,
            tool_versions: None,
            release: None,
            assets: None,
        }
    }

    /// The plan with one of its options set.
    fn with(option: &str, value: &str) -> EnvironmentPlan {
        let mut plan = plan();
        let EnvironmentPlan::ElixirMix {
            lockfile,
            elixir,
            tool_versions,
            release,
            assets,
        } = &mut plan
        else {
            unreachable!()
        };
        match option {
            "lockfile" => *lockfile = value.into(),
            "elixir" => *elixir = Some(value.into()),
            "tool_versions" => *tool_versions = Some(value.into()),
            "release" => *release = Some(value.into()),
            "assets" => *assets = Some(value.into()),
            other => panic!("{other}"),
        }
        plan
    }

    /// The settings of a server with Elixir 1.17.3 and 1.18.4, beneath
    /// `dir`, and one tailwind.
    fn settings(dir: &Path) -> BuildSettings {
        let listed = |release: &str| fake_toolchain(&dir.join(release), release, "27");
        put(dir, "tools/tailwind", "tailwind");
        BuildSettings {
            elixir: vec![listed("1.17.3"), listed("1.18.4")],
            elixir_tools: vec![ElixirTool {
                name: ElixirToolName::Tailwind,
                version: "4.3.3".into(),
                path: dir.join("tools/tailwind"),
            }],
            allowed_hosts: vec!["repo.hex.pm".into()],
            ..BuildSettings::default()
        }
    }

    fn builder_on(dir: &Path, settings: BuildSettings, arch: &str, libc: &str) -> EnvBuilder {
        EnvBuilder::with_platform(
            Layout::new(dir.join("data"), dir.join("run")),
            settings,
            Platform {
                os: "ubuntu".into(),
                os_version: "24.04".into(),
                arch: arch.into(),
                libc: Some(Libc {
                    name: "glibc".into(),
                    version: libc.into(),
                }),
            },
        )
    }

    fn builder(dir: &Path, settings: BuildSettings) -> EnvBuilder {
        builder_on(dir, settings, "x86_64", "2.39")
    }

    #[test]
    fn an_elixir_environment_is_planned_from_the_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        put(&root, "mix.lock", &lock(true));
        let mut settings = settings(tmp.path());
        settings.allowed_hosts.push("git.example".into());
        let b = builder(tmp.path(), settings);
        let mut full = with("tool_versions", "1.18.2-otp-27");
        if let EnvironmentPlan::ElixirMix {
            release, assets, ..
        } = &mut full
        {
            *release = Some("a".into());
            *assets = Some("assets.deploy".into());
        }
        let spec = b.plan(&full, &root, space()).unwrap();
        assert_eq!(spec.kind, EnvKind::ElixirMix);
        assert_eq!(spec.private_space_id, Some(space()));
        assert_eq!(spec.bundle.as_deref(), Some(root.as_path()));
        assert_eq!(spec.lockfile, root.join("mix.lock"));
        assert_eq!(spec.interpreter.version, "1.18.4");
        assert_eq!(
            spec.interpreter.path,
            tmp.path().join("1.18.4/elixir/bin/elixir")
        );
        assert!(spec.rust.is_none() && spec.prebuilt.is_none() && spec.steps.is_empty());
        let elixir = spec.elixir.unwrap();
        assert_eq!(elixir.toolchain.release, "1.18.4");
        assert_eq!(elixir.toolchain.otp, "27.3.4.21");
        assert_eq!(elixir.tools.len(), 1);
        assert_eq!(elixir.hosts, ["git.example", "repo.hex.pm"]);
        assert_eq!(elixir.release.as_deref(), Some("a"));
        assert_eq!(elixir.assets.as_deref(), Some("assets.deploy"));
        assert_eq!(elixir.asked.as_deref(), Some("1.18.2-otp-27"));
        // The project's own setting wins over the file.
        let mut both = full;
        if let EnvironmentPlan::ElixirMix { elixir, .. } = &mut both {
            *elixir = Some("1.17".into());
        }
        let elixir = b.plan(&both, &root, space()).unwrap().elixir.unwrap();
        assert_eq!(elixir.toolchain.release, "1.17.3");
        assert_eq!(elixir.asked.as_deref(), Some("1.17"));
        // Neither: the newest.
        let elixir = b.plan(&plan(), &root, space()).unwrap().elixir.unwrap();
        assert_eq!(elixir.toolchain.release, "1.18.4");
        assert_eq!(elixir.asked, None);
    }

    #[test]
    fn the_key_covers_sources_tools_and_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let root = bundle(dir);
        let base = settings(dir);
        let key_of = |settings: &BuildSettings, plan: &EnvironmentPlan| {
            builder(dir, settings.clone())
                .plan(plan, &root, space())
                .unwrap()
                .key
        };
        let key = || key_of(&base, &plan());
        let first = key();
        assert_eq!(key(), first);

        // What a build does not copy.
        for path in [
            "openseat.toml",
            "deps/x/mix.exs",
            "_build/x",
            ".git/config",
            "apps/a/.git/config",
        ] {
            put(&root, path, "x");
            assert_eq!(key(), first, "{path}");
        }
        // Which version was asked for is not the version that builds.
        assert_eq!(key_of(&base, &with("elixir", "1.18.4")), first);
        assert_eq!(key_of(&base, &with("tool_versions", "1.18.2")), first);

        let mut seen = std::collections::HashSet::from([first]);
        let mut new = |what: &str, key: String| assert!(seen.insert(key), "{what}");
        for (path, text) in [
            ("lib/a.ex", "defmodule A do\nenD\n"),
            ("mix.lock", "%{\n}\n"),
            // Below the root the names are the project's own.
            ("apps/a/deps/x", "x"),
            ("apps/a/_build/x", "x"),
        ] {
            put(&root, path, text);
            new(path, key());
        }

        // The toolchain, each part changed where it is installed.
        let installed = dir.join("1.18.4");
        put(&installed, "erlang/releases/27/OTP_VERSION", "27.3.5\n");
        new("Erlang", key());
        std::fs::rename(
            installed.join("mix/archives/hex-2.8.0/hex-2.8.0"),
            installed.join("mix/archives/hex-2.8.0/hex-2.8.1"),
        )
        .unwrap();
        std::fs::rename(
            installed.join("mix/archives/hex-2.8.0"),
            installed.join("mix/archives/hex-2.8.1"),
        )
        .unwrap();
        new("Hex", key());
        put(&installed, "mix/elixir/1-18-otp-27/rebar3", "another");
        new("Rebar", key());
        new("Elixir", key_of(&base, &with("elixir", "1.17.3")));

        // The asset tools.
        put(dir, "tools/tailwind", "tailwinD");
        new("a tool's file", key());
        let tool = |change: fn(&mut ElixirTool)| {
            let mut settings = base.clone();
            change(&mut settings.elixir_tools[0]);
            key_of(&settings, &plan())
        };
        new("a tool's version", tool(|t| t.version = "4.3.4".into()));
        new("a tool's name", tool(|t| t.name = ElixirToolName::Esbuild));
        let mut none = base.clone();
        none.elixir_tools.clear();
        new("no tool", key_of(&none, &plan()));

        // The settings, which cannot stand for each other.
        new("release", key_of(&base, &with("release", "a")));
        new("assets", key_of(&base, &with("assets", "a")));

        // The space, the platform and the backend.
        let b = builder(dir, base.clone());
        let other = b.plan(&plan(), &root, SpaceId::new()).unwrap();
        new("the space", other.key);
        for (arch, libc) in [("aarch64", "2.39"), ("x86_64", "2.40")] {
            let b = builder_on(dir, base.clone(), arch, libc);
            new(arch, b.plan(&plan(), &root, space()).unwrap().key);
        }
        let mut systemd = base.clone();
        systemd.backend = "systemd".into();
        new("the backend", key_of(&systemd, &plan()));
    }

    #[test]
    fn a_name_that_reads_as_an_option_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        for what in ["release", "assets"] {
            for bad in ["--eval", "a b", "A", "a\nb", "a\n", ""] {
                let e = b.plan(&with(what, bad), &root, space()).unwrap_err();
                assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{what} {bad:?}");
                assert!(e.message.contains(&format!("`{what}`")), "{e}");
            }
            b.plan(&with(what, "a_1"), &root, space()).unwrap();
        }
    }

    /// Also of a plan that no definition of this process made.
    #[test]
    fn a_version_that_is_none_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        let long = "1".repeat(65);
        for (option, named) in [
            ("elixir", "`elixir`"),
            ("tool_versions", "`.tool-versions`"),
        ] {
            for bad in ["", "1.18`", "1.18\n", &long] {
                let e = b.plan(&with(option, bad), &root, space()).unwrap_err();
                assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{bad:?}: {e}");
                assert!(e.message.contains(named), "{e}");
            }
        }
    }

    #[test]
    fn what_a_build_could_not_use_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let good = settings(tmp.path());
        let refused = |settings: &BuildSettings, plan: &EnvironmentPlan| {
            builder(tmp.path(), settings.clone())
                .plan(plan, &root, space())
                .unwrap_err()
        };
        let e = refused(&good, &with("lockfile", "apps/a/mix.lock"));
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing, "{e}");
        let e = refused(&good, &with("elixir", "1.16"));
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{e}");

        let mut denied = good.clone();
        denied.allowed_hosts.clear();
        let e = refused(&denied, &plan());
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied, "{e}");
        assert!(e.message.contains("`repo.hex.pm`"), "{e}");

        // A listed tool that is gone, and a toolchain that is broken: both
        // are the operator's, and say where to look.
        let mut gone = good.clone();
        gone.elixir_tools[0].path = tmp.path().join("nothing");
        let e = refused(&gone, &plan());
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{e}");
        assert!(e.message.contains("[[elixir.tools]]"), "{e}");
        std::fs::remove_file(tmp.path().join("1.18.4/erlang/bin/erl")).unwrap();
        let e = refused(&good, &plan());
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{e}");
        assert!(e.message.contains("[[interpreters.elixir]]"), "{e}");

        std::os::unix::fs::symlink("/etc/passwd", root.join("lib/l")).unwrap();
        let e = refused(&good, &with("elixir", "1.17"));
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{e}");
        assert!(e.message.contains("`lib/l`"), "{e}");
        assert!(e.message.contains("an Elixir build"), "{e}");
        assert!(
            e.message.contains(
                "replace it with the file itself, or leave it out with `.openseatignore`"
            ),
            "{e}"
        );
        put(&root, "mix.lock", "%{\"a\" => System.halt()}\n");
        let e = refused(&good, &plan());
        assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{e}");

        let step = openseat_types::plan::PlanStep {
            command: vec!["make".into()],
            env: Default::default(),
        };
        let e = crate::env::refuse_steps_for_programs(&plan(), &[step]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{e}");
    }

    #[test]
    fn podman_and_kubernetes_refuse_elixir_at_plan() {
        let refused = [
            crate::podman::kind::build::plan_refused(&plan(), &[]).unwrap_err(),
            crate::env::refuse_programs(&plan(), "kubernetes").unwrap_err(),
        ];
        for (e, kind) in refused.iter().zip(["podman", "kubernetes"]) {
            assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
            assert!(e.message.contains(&format!("`{kind}`")), "{e}");
            assert!(e.message.contains("Elixir content"), "{e}");
        }
        // Nor is one planned in an image by another way.
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let e = builder(tmp.path(), settings(tmp.path()))
            .plan_in_image(&plan(), &root, space(), "sha256:ab")
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
    }

    /// Until the build exists (the next pieces of EL3), `prepare` says so,
    /// starts nothing and leaves no environment.
    #[tokio::test]
    async fn a_planned_elixir_environment_is_not_built_yet() {
        struct NoBuild;
        impl BuildRunner for NoBuild {
            async fn run(&self, _job: &BuildJob) -> Result<BuildOutcome> {
                panic!("a build was started");
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        let spec = b.plan(&plan(), &root, space()).unwrap();
        let key = spec.key.clone();
        let e = b
            .prepare(spec, LogSink::discard(), &NoBuild)
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
        assert!(e.message.contains("does not build Elixir"), "{e}");
        assert!(b.record(&key).is_none());
    }

    #[test]
    fn a_probe_is_not_kept_from_one_plan_to_the_next() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        let first = b.plan(&plan(), &root, space()).unwrap().key;
        put(
            &tmp.path().join("1.18.4"),
            "erlang/releases/27/OTP_VERSION",
            "27.3.5\n",
        );
        assert_ne!(b.plan(&plan(), &root, space()).unwrap().key, first);
    }
}
