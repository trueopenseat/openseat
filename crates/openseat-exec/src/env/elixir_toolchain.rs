//! Elixir toolchains the operator lists in `[[interpreters.elixir]]`, and
//! the asset tools of `[[elixir.tools]]` (EL2).
//!
//! A toolchain is four things the operator installed: Elixir, with `mix`
//! beside it, Erlang, and a `MIX_HOME` with Hex and Rebar. Each is taken at
//! its real place: a distribution's `/usr/bin/elixir` is a link into
//! `/usr/lib/elixir`, and `mix` lies beside the target. Nothing here starts
//! a program of a bundle.

use super::interpreters::{Version, match_interpreter};
use super::toolchain::{run_hearing, run_with, sha256_of};
use crate::backend::Interpreter;
use openseat_types::config::{ElixirInterpreter, ElixirTool, ElixirToolName};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::{ELIXIR_PARTS, elixir_part_missing};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a listed toolchain is. Every path is a real one, without links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElixirToolchain {
    /// The program, `<elixir_dir>/bin/elixir`.
    pub elixir: PathBuf,
    /// The directory of Elixir: it has `bin/elixir`, `bin/mix` and `lib`.
    pub elixir_dir: PathBuf,
    /// The directory of Erlang: it has `bin/erl`.
    pub erlang_dir: PathBuf,
    pub mix_home: PathBuf,
    /// The version Elixir reports, for example `1.18.4`.
    pub release: String,
    /// The version of Erlang/OTP: `27.3.4` where Erlang's own directory
    /// says it, else the major version that Elixir reports, `27`. What
    /// comes before the first dot is always the major version.
    pub otp: String,
    /// The version of Hex, as its directory's name gives it.
    pub hex: String,
    /// The SHA-256 of Rebar's file: neither its name nor its directory says
    /// a version.
    pub rebar: String,
}

/// How long `elixir --version`, and a tool asked for its version, may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long each command of [`try_out`] may take.
const TRY_TIMEOUT: Duration = Duration::from_secs(60);

/// Ask a listed toolchain what it is. Elixir is started once, for
/// `--version`; Hex and Rebar are read from the names beneath `mix_home`.
pub fn probe(listed: &ElixirInterpreter) -> std::result::Result<ElixirToolchain, String> {
    let (elixir, elixir_dir) = program(&listed.path, "elixir")?;
    if !elixir_dir.join("bin/mix").is_file() {
        return Err(format!(
            "there is no `mix` beside {}; `path` must name the `elixir` of a whole installation",
            elixir.display()
        ));
    }
    let (_, erlang_dir) = program(&listed.erlang.join("bin/erl"), "erl")
        .map_err(|why| format!("{why}; `erlang` must be the directory with bin/erl"))?;
    let mix_home = std::fs::canonicalize(&listed.mix_home)
        .map_err(|e| format!("mix_home {}: {}", listed.mix_home.display(), e.kind()))?;

    let shown = elixir.display();
    let said = run_with(&elixir, &["--version"], PROBE_TIMEOUT, |command| {
        command
            .env("PATH", search_path(&[&erlang_dir]))
            .env("LANG", "C.UTF-8")
            .env("MIX_HOME", &mix_home);
    })?;
    let word_after = |start: &str| {
        said.lines()
            .find_map(|line| line.strip_prefix(start))
            .and_then(|rest| rest.split_whitespace().next())
            .filter(|word| word.starts_with(|c: char| c.is_ascii_digit()))
    };
    let release = word_after("Elixir ")
        .ok_or_else(|| format!("{shown} --version does not say `Elixir` and a version"))?;
    let major = word_after("Erlang/OTP ")
        .ok_or_else(|| format!("{shown} --version does not say `Erlang/OTP` and a version"))?;

    // Both are looked for, so that both can be named at once.
    let install = |what: &str| {
        format!(
            "install it with `PATH={}:$PATH MIX_HOME={} mix local.{what} --force`",
            search_path(&[&elixir_dir, &erlang_dir]),
            mix_home.display()
        )
    };
    let hex = hex_version(&mix_home, || install("hex"));
    let rebar = rebar_digest(&mix_home, release, major, || install("rebar"));
    let (hex, rebar) = match (hex, rebar) {
        (Ok(hex), Ok(rebar)) => (hex, rebar),
        (Err(one), Err(other)) => return Err(format!("{one}; {other}")),
        (Err(why), _) | (_, Err(why)) => return Err(why),
    };
    // The helper opens these without following a link, and refuses the
    // build otherwise. Last, since what is missing above says how to get it.
    for (whole, parts) in [&elixir_dir, &erlang_dir, &mix_home]
        .into_iter()
        .zip(ELIXIR_PARTS)
    {
        for part in parts {
            if !std::fs::symlink_metadata(whole.join(part)).is_ok_and(|m| m.is_dir()) {
                return Err(elixir_part_missing(whole, part));
            }
        }
    }
    Ok(ElixirToolchain {
        release: release.to_owned(),
        otp: otp_version(&erlang_dir, major),
        elixir,
        elixir_dir,
        erlang_dir,
        mix_home,
        hex,
        rebar,
    })
}

/// The real place of a program and the directory above its `bin`. A version
/// manager's shim is not in a `bin`, and is refused so.
fn program(path: &Path, name: &str) -> std::result::Result<(PathBuf, PathBuf), String> {
    let real =
        std::fs::canonicalize(path).map_err(|e| format!("{}: {}", path.display(), e.kind()))?;
    let dir = real
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|n| n == "bin"))
        .and_then(Path::parent)
        .filter(|_| real.is_file() && real.file_name().is_some_and(|n| n == name));
    match dir {
        Some(dir) => Ok((real.clone(), dir.to_path_buf())),
        None => Err(format!(
            "{} is really {}, which is not the bin/{name} of an installation",
            path.display(),
            real.display()
        )),
    }
}

/// The `bin` of each directory, then those of the system. The configuration
/// takes no path with a `:`.
fn search_path(dirs: &[&Path]) -> String {
    dirs.iter()
        .map(|dir| dir.join("bin").to_string_lossy().into_owned())
        .chain(["/usr/bin".to_owned(), "/bin".to_owned()])
        .collect::<Vec<_>>()
        .join(":")
}

/// The version in `releases/<major>/OTP_VERSION`, if it is one of `major`.
/// Erlang marks a patched installation with `**` at its end.
fn otp_version(erlang_dir: &Path, major: &str) -> String {
    let file = erlang_dir.join("releases").join(major).join("OTP_VERSION");
    std::fs::read_to_string(file)
        .ok()
        .map(|text| text.trim().trim_end_matches('*').to_owned())
        .filter(|full| full.split('.').next() == Some(major))
        .filter(|full| {
            full.len() <= 64
                && full
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        })
        .unwrap_or_else(|| major.to_owned())
}

/// The version of the one Hex in `archives/hex-<version>/`. With two, which
/// one Mix takes is not known.
fn hex_version(
    mix_home: &Path,
    install: impl Fn() -> String,
) -> std::result::Result<String, String> {
    let archives = mix_home.join("archives");
    let mut found: Vec<String> = std::fs::read_dir(&archives)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let version = name.strip_prefix("hex-")?;
            (version.starts_with(|c: char| c.is_ascii_digit())
                && entry.path().join(&name).join("ebin").is_dir())
            .then(|| version.to_owned())
        })
        .collect();
    found.sort();
    match found.len() {
        0 => Err(format!(
            "there is no Hex in {}; {}",
            archives.display(),
            install()
        )),
        1 => Ok(found.remove(0)),
        _ => Err(format!(
            "there is more than one Hex in {} ({}); remove all but one",
            archives.display(),
            found.join(", ")
        )),
    }
}

/// The digest of the `rebar3` this Elixir uses. A `mix_home` that another
/// Elixir filled may have it in a place where this one does not look.
fn rebar_digest(
    mix_home: &Path,
    release: &str,
    otp: &str,
    install: impl Fn() -> String,
) -> std::result::Result<String, String> {
    let path = mix_home.join(rebar_place(release, otp));
    if !path.is_file() {
        return Err(format!(
            "there is no Rebar at {}, where this Elixir looks for it; {}",
            path.display(),
            install()
        ));
    }
    digest(&path).ok_or_else(|| format!("Rebar, {}, cannot be read", path.display()))
}

/// Where Mix keeps Rebar in its home: for each minor version of Elixir and,
/// from 1.18.4 on, each major version of Erlang.
fn rebar_place(release: &str, otp: &str) -> PathBuf {
    let minor = release.split('.').take(2).collect::<Vec<_>>().join("-");
    let numbers = release.split('-').next().and_then(Version::parse);
    let with_otp = numbers >= Version::parse("1.18.4");
    Path::new("elixir")
        .join(if with_otp {
            format!("{minor}-otp-{otp}")
        } else {
            minor
        })
        .join("rebar3")
}

fn digest(path: &Path) -> Option<String> {
    Some(
        sha256_of(path)?
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// Picks the listed toolchain for a project (EL-21).
///
/// `wanted` is `[runtime] elixir`, matched as Python's version is, so that an
/// exact version can be asked for. Without it, `tool_versions` is the version
/// that `.tool-versions` gives for `elixir`, such as `1.18.2-otp-27`: the
/// newest listed release of the same major and minor version is taken.
/// Without either, the newest listed. Fails with
/// `restore.interpreter_unavailable`, naming what is listed.
pub fn choose<'a>(
    wanted: Option<&str>,
    tool_versions: Option<&str>,
    listed: &'a [ElixirInterpreter],
) -> Result<&'a ElixirInterpreter> {
    let given = |text: Option<&'_ str>| {
        text.map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    };
    if listed.is_empty() {
        return Err(Error::new(
            ErrorCode::RestoreInterpreterUnavailable,
            "no Elixir is listed on this server. The operator adds an \
             `[[interpreters.elixir]]` entry",
        ));
    }
    if let Some(wanted) = given(wanted) {
        return matching(&wanted, listed);
    }
    let Some(asked) = given(tool_versions) else {
        return matching(">=0", listed);
    };
    // Erlang's part, a patch and a pre-release do not count.
    let release = asked.split('-').next().unwrap_or("");
    let minor = release.split('.').take(2).collect::<Vec<_>>().join(".");
    let found = if Version::parse(release).is_some() && minor.contains('.') {
        matching(&format!("=={minor}.*"), listed)
    } else {
        // Not a release: refused with the list, as a version that is not one.
        matching(&asked, listed)
    };
    found.map_err(|mut e| {
        e.message = format!("`.tool-versions` asks for Elixir `{asked}`: {}", e.message);
        e
    })
}

fn matching<'a>(wanted: &str, listed: &'a [ElixirInterpreter]) -> Result<&'a ElixirInterpreter> {
    let installed: Vec<Interpreter> = listed
        .iter()
        .map(|entry| Interpreter {
            version: entry.version.clone(),
            path: entry.path.clone(),
        })
        .collect();
    let found = match_interpreter("Elixir", wanted, &installed)?;
    // A version is listed once.
    listed
        .iter()
        .find(|entry| entry.version == found.version)
        .ok_or_else(|| {
            Error::new(
                ErrorCode::RestoreInterpreterUnavailable,
                format!("no listed Elixir is `{wanted}`"),
            )
        })
}

/// An asset tool a build is given a copy of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedTool {
    pub name: ElixirToolName,
    pub version: String,
    pub path: PathBuf,
    pub sha256: String,
}

/// The tools every build is given: each listed `tailwind`, whose file's name
/// has its version, and the newest `esbuild`, whose file's name has none.
/// `esbuild` first, then by version.
pub fn placed(listed: &[ElixirTool]) -> std::result::Result<Vec<PlacedTool>, String> {
    let mut tools: Vec<(Option<Version>, &ElixirTool)> = listed
        .iter()
        .map(|tool| (Version::parse(&tool.version), tool))
        .collect();
    tools.sort_by(|(a, x), (b, y)| x.name.cmp(&y.name).then_with(|| a.cmp(b)));
    let newest = tools
        .iter()
        .rposition(|(_, tool)| tool.name == ElixirToolName::Esbuild);
    tools
        .into_iter()
        .enumerate()
        .filter(|(at, (_, tool))| match tool.name {
            ElixirToolName::Esbuild => Some(*at) == newest,
            ElixirToolName::Tailwind => true,
        })
        .map(|(_, (_, tool))| {
            Ok(PlacedTool {
                name: tool.name,
                version: tool.version.clone(),
                path: tool.path.clone(),
                sha256: digest(&tool.path).ok_or_else(|| {
                    format!(
                        "{} {}: {} cannot be read",
                        tool.name,
                        tool.version,
                        tool.path.display()
                    )
                })?,
            })
        })
        .collect()
}

/// The version a listed tool reports, by its own program with an empty
/// environment.
pub fn tool_version(tool: &ElixirTool) -> std::result::Result<String, String> {
    // `tailwindcss --version` is not an option of it: it starts a build that
    // does not end. Its help begins with its name and version.
    let (argument, before) = match tool.name {
        ElixirToolName::Esbuild => ("--version", ""),
        ElixirToolName::Tailwind => ("--help", "tailwindcss v"),
    };
    let said = run_with(&tool.path, &[argument], PROBE_TIMEOUT, |_| {})?;
    said.split_once(before)
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .filter(|word| word.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("{} {argument} gives no version", tool.path.display()))
}

/// What [`try_out`] asks Mix: the Rebar and the Hex it uses, one on a line.
const QUESTION: &str = "IO.puts([\"rebar=\", Mix.Rebar.local_rebar_path(:rebar3)]); \
     IO.puts([\"hex=\", if(Code.ensure_loaded?(Hex), do: apply(Hex, :version, []), else: \"none\")])";

/// Mix shows a project only the applications of Erlang's that it names.
const SAMPLE_PROJECT: &str = "defmodule Sample.MixProject do\n  use Mix.Project\n  \
     def project, do: [app: :sample, version: \"0.1.0\"]\n  \
     def application, do: [extra_applications: [:public_key]]\nend\n";

/// It reads a header of Erlang's, as common packages do: a distribution has
/// the headers in a package of their own.
const SAMPLE_MODULE: &str = "defmodule Sample do\n  require Record\n  \
     @certificate Record.extract(:OTPCertificate, from_lib: \"public_key/include/public_key.hrl\")\n  \
     def fields, do: length(@certificate)\nend\n";

/// Whether the parts of a toolchain work together, tried in `dir`, an empty
/// directory: Mix itself is asked which Hex and Rebar it uses, which must be
/// those [`probe`] found, and compiles a small project of the Hub's own with
/// the first commands of a build and Hex told to stay offline.
pub fn try_out(found: &ElixirToolchain, dir: &Path) -> std::result::Result<(), String> {
    let failed = |e: std::io::Error| format!("cannot write a project to compile: {}", e.kind());
    let (empty, project) = (dir.join("empty"), dir.join("project"));
    std::fs::create_dir(&empty).map_err(failed)?;
    std::fs::create_dir_all(project.join("lib")).map_err(failed)?;
    std::fs::write(project.join("mix.exs"), SAMPLE_PROJECT).map_err(failed)?;
    std::fs::write(project.join("lib/sample.ex"), SAMPLE_MODULE).map_err(failed)?;

    let said = mix(found, dir, &empty, &["run", "--no-mix-exs", "-e", QUESTION])?;
    let answer = |name: &str| said.lines().find_map(|line| line.strip_prefix(name));
    let (Some(rebar), Some(hex)) = (answer("rebar="), answer("hex=")) else {
        return Err("Mix does not say which Hex and Rebar it uses".to_owned());
    };
    if digest(Path::new(rebar)).as_deref() != Some(&found.rebar) {
        return Err(format!(
            "Mix looks for Rebar at {rebar}, which is not the one of mix_home; fill mix_home \
             with this Elixir's own `mix local.rebar --force`"
        ));
    }
    // The name of Hex's directory may go on after the version.
    if found.hex != hex && !found.hex.starts_with(&format!("{hex}-")) {
        return Err(format!(
            "Mix finds Hex `{hex}`, and mix_home has {}; fill mix_home with this Elixir's own \
             `mix local.hex --force`",
            found.hex
        ));
    }
    mix(found, dir, &project, &["deps.compile"])?;
    mix(found, dir, &project, &["compile", "--no-deps-check"])?;
    Ok(())
}

/// Runs one Mix command in `at` with the variables of a build; what it
/// writes besides goes to `dir`.
fn mix(
    found: &ElixirToolchain,
    dir: &Path,
    at: &Path,
    command: &[&str],
) -> std::result::Result<String, String> {
    let args: Vec<&str> = ["-S", "mix"].iter().chain(command).copied().collect();
    run_hearing(&found.elixir, &args, TRY_TIMEOUT, |command| {
        command
            .current_dir(at)
            .env("PATH", search_path(&[&found.elixir_dir, &found.erlang_dir]))
            .env("LANG", "C.UTF-8")
            .env("MIX_ENV", "prod")
            .env("MIX_HOME", &found.mix_home)
            .env("HEX_HOME", dir.join("hex"))
            .env("HEX_OFFLINE", "1")
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("ERL_CRASH_DUMP_BYTES", "0");
    })
    .map_err(|failed| {
        let (why, words) = (failed.why, one_line(&failed.errors));
        if words.is_empty() {
            return why;
        }
        let hint = if words.contains(".hrl") {
            ". Erlang's header files are missing: install them (on Debian and Ubuntu the \
             packages are elixir, erlang-nox and erlang-dev)"
        } else {
            ""
        };
        let shown = &words[..words.floor_char_boundary(ERRORS_SHOWN)];
        format!("{why}: {shown}{hint}")
    })
}

/// How much of what Mix wrote to its standard error is shown, in bytes.
const ERRORS_SHOWN: usize = 600;

/// What a program wrote, on one line.
fn one_line(text: &[u8]) -> String {
    String::from_utf8_lossy(text)
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn script(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn says(release: &str, otp: &str) -> String {
        format!(
            "cat <<'EOF'\nErlang/OTP {otp} [erts-15.2.7] [source] [64-bit] [smp:4:4]\n\n\
             Elixir {release} (compiled with Erlang/OTP {otp})\nEOF"
        )
    }

    /// A toolchain of shell scripts in `dir`: `elixir`, `erlang` and `mix`.
    pub fn fake_toolchain(dir: &Path, release: &str, otp: &str) -> ElixirInterpreter {
        script(&dir.join("elixir/bin/elixir"), &says(release, otp));
        script(&dir.join("elixir/bin/mix"), "exit 1");
        script(&dir.join("erlang/bin/erl"), "exit 1");
        std::fs::create_dir_all(dir.join("elixir/lib")).unwrap();
        std::fs::create_dir_all(dir.join("erlang/lib")).unwrap();
        let releases = dir.join("erlang/releases").join(otp);
        std::fs::create_dir_all(&releases).unwrap();
        std::fs::write(releases.join("OTP_VERSION"), format!("{otp}.3.4.21\n")).unwrap();
        let mix = dir.join("mix");
        std::fs::create_dir_all(mix.join("archives/hex-2.8.0/hex-2.8.0/ebin")).unwrap();
        std::fs::create_dir_all(mix.join("archives/phx_new-1.8.19/phx_new-1.8.19/ebin")).unwrap();
        script(&mix.join(rebar_place(release, otp)), "exit 1");
        ElixirInterpreter {
            version: release.into(),
            path: dir.join("elixir/bin/elixir"),
            erlang: dir.join("erlang"),
            mix_home: mix,
        }
    }

    /// A temporary directory by its real path.
    fn place() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        (tmp, dir)
    }

    #[test]
    fn a_toolchain_is_probed_by_its_own_program_and_the_names_of_its_files() {
        let (_tmp, dir) = place();
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        let found = probe(&listed).unwrap();
        assert_eq!(found.elixir, dir.join("elixir/bin/elixir"));
        assert_eq!(found.elixir_dir, dir.join("elixir"));
        assert_eq!(found.erlang_dir, dir.join("erlang"));
        assert_eq!(found.mix_home, dir.join("mix"));
        assert_eq!(
            (
                found.release.as_str(),
                found.otp.as_str(),
                found.hex.as_str()
            ),
            ("1.18.4", "27.3.4.21", "2.8.0")
        );
        // Rebar's file has no version in its name: its content stands for it.
        assert_eq!(found.rebar.len(), 64);
        script(&dir.join("mix/elixir/1-18-otp-27/rebar3"), "exit 2");
        assert_ne!(probe(&listed).unwrap().rebar, found.rebar);
        // Without the file of the exact version, the major version is known.
        std::fs::remove_file(dir.join("erlang/releases/27/OTP_VERSION")).unwrap();
        assert_eq!(probe(&listed).unwrap().otp, "27");
        // A file of another version is not believed.
        std::fs::write(dir.join("erlang/releases/27/OTP_VERSION"), "26.1\n").unwrap();
        assert_eq!(probe(&listed).unwrap().otp, "27");
    }

    /// As a distribution installs it: `/usr/bin/elixir` and `/usr/bin/erl`
    /// are links into `/usr/lib`.
    #[test]
    fn a_linked_elixir_is_probed_at_its_real_place() {
        let (_tmp, dir) = place();
        let made = fake_toolchain(&dir.join("made"), "1.18.4", "27");
        std::fs::create_dir_all(dir.join("usr/lib")).unwrap();
        std::fs::create_dir_all(dir.join("usr/bin")).unwrap();
        for (from, to) in [
            ("made/elixir", "usr/lib/elixir"),
            ("made/erlang", "usr/lib/erlang"),
        ] {
            std::fs::rename(dir.join(from), dir.join(to)).unwrap();
        }
        symlink("../lib/elixir/bin/elixir", dir.join("usr/bin/elixir")).unwrap();
        symlink("../lib/erlang/bin/erl", dir.join("usr/bin/erl")).unwrap();
        let listed = ElixirInterpreter {
            version: "1.18.4".into(),
            path: dir.join("usr/bin/elixir"),
            erlang: dir.join("usr"),
            mix_home: made.mix_home,
        };
        let found = probe(&listed).unwrap();
        assert_eq!(found.elixir_dir, dir.join("usr/lib/elixir"));
        assert!(found.elixir_dir.join("bin/mix").is_file());
        assert_eq!(found.elixir, dir.join("usr/lib/elixir/bin/elixir"));
        assert_eq!(found.erlang_dir, dir.join("usr/lib/erlang"));
    }

    #[test]
    fn a_probe_gives_the_program_nothing_but_a_path_a_language_and_mix_home() {
        let (_tmp, dir) = place();
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        let seen = dir.join("seen");
        script(
            &listed.path,
            &format!(
                "{{ echo \"$@\"; pwd; env | grep -v -e '^_=' -e '^PWD=' -e '^SHLVL=' | sort; }} > {}\n{}",
                seen.display(),
                says("1.18.4", "27")
            ),
        );
        probe(&listed).unwrap();
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            format!(
                "--version\n/\nLANG=C.UTF-8\nMIX_HOME={0}/mix\nPATH={0}/erlang/bin:/usr/bin:/bin\n",
                dir.display()
            )
        );
    }

    #[test]
    fn what_is_missing_is_named_with_the_command_that_installs_it() {
        let (_tmp, dir) = place();
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        let refused = |listed: &ElixirInterpreter, parts: &[&str]| {
            let why = probe(listed).unwrap_err();
            for part in parts {
                assert!(why.contains(part), "`{part}` is not in: {why}");
            }
        };
        // Both are said at once.
        std::fs::remove_dir_all(dir.join("mix/archives/hex-2.8.0")).unwrap();
        std::fs::remove_dir_all(dir.join("mix/elixir")).unwrap();
        let home = format!("MIX_HOME={}", dir.join("mix").display());
        refused(
            &listed,
            &["Hex", "mix local.hex", &home, "Rebar", "mix local.rebar"],
        );
        // The Rebar of another Elixir is not this one's.
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        std::fs::rename(
            dir.join("mix/elixir/1-18-otp-27"),
            dir.join("mix/elixir/1-17-otp-27"),
        )
        .unwrap();
        refused(&listed, &["1-18-otp-27", "mix local.rebar"]);
        // Two of Hex: which one Mix takes is not known.
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        std::fs::create_dir_all(dir.join("mix/archives/hex-2.7.0/hex-2.7.0/ebin")).unwrap();
        refused(&listed, &["2.7.0", "2.8.0"]);
        std::fs::remove_dir_all(dir.join("mix/archives/hex-2.7.0")).unwrap();

        let absent = |change: fn(&mut ElixirInterpreter)| {
            let mut other = listed.clone();
            change(&mut other);
            other
        };
        refused(&absent(|l| l.erlang = "/nonexistent".into()), &["bin/erl"]);
        refused(
            &absent(|l| l.path = "/nonexistent/elixir".into()),
            &["/nonexistent/elixir"],
        );
        refused(
            &absent(|l| l.mix_home = "/nonexistent".into()),
            &["mix_home"],
        );
        // A shim of a version manager has no `mix` in a `bin` beside it.
        script(&dir.join("shims/elixir"), "exit 0");
        let mut shim = listed.clone();
        shim.path = dir.join("shims/elixir");
        refused(&shim, &["bin/elixir"]);
        std::fs::remove_file(dir.join("elixir/bin/mix")).unwrap();
        refused(&listed, &["`mix`"]);
        script(&dir.join("elixir/bin/mix"), "exit 1");
        script(&listed.path, "echo hello");
        refused(&listed, &["--version"]);
        script(&listed.path, "exit 3");
        refused(&listed, &["failed"]);
    }

    /// The helper opens these without following a link; a listed toolchain
    /// that it would refuse is refused here, in the same words.
    #[test]
    fn a_part_that_is_missing_or_a_link_is_refused_as_the_helper_does() {
        let (_tmp, dir) = place();
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        for (whole, part) in [
            ("elixir", "lib"),
            ("erlang", "lib"),
            ("mix", "archives"),
            ("mix", "elixir"),
        ] {
            let (at, away) = (dir.join(whole).join(part), dir.join("away"));
            let refused = elixir_part_missing(&dir.join(whole), part);
            std::fs::rename(&at, &away).unwrap();
            symlink(&away, &at).unwrap();
            assert_eq!(probe(&listed).unwrap_err(), refused);
            std::fs::remove_file(&at).unwrap();
            if part == "lib" {
                assert_eq!(probe(&listed).unwrap_err(), refused);
            }
            std::fs::rename(&away, &at).unwrap();
            probe(&listed).unwrap();
        }
    }

    fn listed(versions: &[&str]) -> Vec<ElixirInterpreter> {
        versions
            .iter()
            .map(|v| ElixirInterpreter {
                version: (*v).to_owned(),
                path: format!("/opt/elixir/{v}/bin/elixir").into(),
                erlang: "/opt/erlang".into(),
                mix_home: "/opt/mix".into(),
            })
            .collect()
    }

    #[test]
    fn a_tool_versions_file_chooses_by_major_and_minor() {
        let list = listed(&["1.17.3", "1.18.1", "1.18.4"]);
        let pick = |wanted: Option<&str>, file: Option<&str>| {
            choose(wanted, file, &list).map(|i| i.version.clone())
        };
        assert_eq!(pick(None, Some("1.18.2-otp-27")).unwrap(), "1.18.4");
        // Also where the exact version is listed.
        assert_eq!(pick(None, Some("1.18.1-otp-27")).unwrap(), "1.18.4");
        assert_eq!(pick(None, Some(" 1.17 ")).unwrap(), "1.17.3");
        let e = pick(None, Some("1.19.0")).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable);
        for part in ["1.19.0", ".tool-versions", "1.17.3, 1.18.1, 1.18.4"] {
            assert!(e.message.contains(part), "{}", e.message);
        }
        // `[runtime] elixir` wins, and may name an exact version.
        assert_eq!(pick(Some("1.18.1"), Some("1.17.3")).unwrap(), "1.18.1");
        assert_eq!(pick(Some("1.17"), Some("1.18.2")).unwrap(), "1.17.3");
        assert_eq!(pick(Some(">=1.17,<1.18.4"), None).unwrap(), "1.18.1");
        let e = pick(Some("1.16"), Some("1.18.2")).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable);
        // Neither: the newest listed.
        assert_eq!(pick(None, None).unwrap(), "1.18.4");
        assert_eq!(pick(Some(""), Some("")).unwrap(), "1.18.4");
        // Newest by number, not by text.
        let ten = listed(&["1.9.4", "1.10.1"]);
        assert_eq!(choose(None, None, &ten).unwrap().version, "1.10.1");
        // An entry `1.18` beside `1.18.4` is the older.
        let short = listed(&["1.18", "1.18.4"]);
        let found = choose(None, Some("1.18.0"), &short).unwrap();
        assert_eq!(found.version, "1.18.4");
        // What names no release is refused, not guessed at.
        for odd in ["system", "ref:main", "main-otp-27", "path:/x", "1", "1.x"] {
            let e = pick(None, Some(odd)).unwrap_err();
            assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{odd}");
            assert!(e.message.contains(odd), "{}", e.message);
        }
        let e = choose(None, None, &[]).unwrap_err();
        assert!(
            e.message.contains("[[interpreters.elixir]]"),
            "{}",
            e.message
        );
        assert!(choose(Some("1.18"), None, &[]).is_err());
    }

    fn tool(name: ElixirToolName, version: &str, path: PathBuf) -> ElixirTool {
        ElixirTool {
            name,
            version: version.into(),
            path,
        }
    }

    #[test]
    fn every_tailwind_and_the_newest_esbuild_are_placed() {
        use ElixirToolName::{Esbuild, Tailwind};
        let (_tmp, dir) = place();
        let made = |name: &str| {
            std::fs::write(dir.join(name), name).unwrap();
            dir.join(name)
        };
        let list = [
            tool(Esbuild, "0.9.7", made("a")),
            tool(Tailwind, "4.3.3", made("b")),
            tool(Esbuild, "0.25.4", made("c")),
            tool(Tailwind, "3.4.17", made("d")),
        ];
        let found = placed(&list).unwrap();
        let versions: Vec<_> = found.iter().map(|t| (t.name, t.version.as_str())).collect();
        assert_eq!(
            versions,
            [
                (Esbuild, "0.25.4"),
                (Tailwind, "3.4.17"),
                (Tailwind, "4.3.3")
            ]
        );
        // The SHA-256 of "c".
        assert_eq!(
            found[0].sha256,
            "2e7d2c03a9507ae265ecf5b5356885a53393a2029d241394997265a1a25aefc6"
        );
        assert_eq!(found[0].path, dir.join("c"));
        assert!(placed(&[]).unwrap().is_empty());
        let e = placed(&[tool(Tailwind, "4.3.3", dir.join("no"))]).unwrap_err();
        assert!(e.contains("tailwind 4.3.3") && e.contains("/no"), "{e}");
    }

    #[test]
    fn a_tool_is_asked_for_its_version_in_its_own_way() {
        use ElixirToolName::{Esbuild, Tailwind};
        let (_tmp, dir) = place();
        // `tailwindcss --version` does not end: it is asked for its help.
        script(
            &dir.join("tw"),
            "[ \"$1\" = --help ] || exit 9\nprintf '\\342\\211\\210 tailwindcss v4.3.3\\n\\nUsage:\\n'",
        );
        script(
            &dir.join("es"),
            "[ \"$1\" = --version ] || exit 9\necho 0.25.4",
        );
        script(&dir.join("other"), "echo hello");
        let ask = |name, file: &str| tool_version(&tool(name, "1.0.0", dir.join(file)));
        assert_eq!(ask(Tailwind, "tw").unwrap(), "4.3.3");
        assert_eq!(ask(Esbuild, "es").unwrap(), "0.25.4");
        assert!(ask(Tailwind, "other").unwrap_err().contains("version"));
        assert!(ask(Esbuild, "other").unwrap_err().contains("version"));
        assert!(ask(Esbuild, "absent").is_err());
    }

    #[test]
    fn errors_without_end_are_stopped_and_long_ones_are_read_whole() {
        let (_tmp, dir) = place();
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        let found = probe(&listed).unwrap();
        let try_in = |name: &str, body: &str| {
            script(&listed.path, body);
            let at = dir.join(name);
            std::fs::create_dir(&at).unwrap();
            let said = try_out(&found, &at).unwrap_err();
            (said, at)
        };
        let started = std::time::Instant::now();
        let (e, at) = try_in("endless", "yes broken >&2");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(e.contains("says too much: broken broken"), "{e}");
        assert!(e.len() < 1000, "{}", e.len());
        // Nothing of it is written to the directory.
        let files = std::fs::read_dir(&at).unwrap().count();
        assert_eq!(files, 2, "`empty` and `project` alone");
        // The cause may stand far behind the first words.
        let (e, _) = try_in(
            "late",
            "i=0; while [ $i -lt 200 ]; do echo a line of warnings; i=$((i+1)); done >&2\n\
             echo 'cannot find public_key.hrl' >&2; exit 1",
        );
        assert!(e.contains("failed") && e.contains("erlang-dev"), "{e}");
        assert!(!e.contains("public_key.hrl") && e.len() < 1000, "{e}");
    }

    /// 1.18.3 and 1.18.4 look for Rebar in two places, and a `mix_home` that
    /// the one filled does not serve the other (EL-29).
    #[test]
    fn rebar_is_found_where_the_listed_elixir_looks_for_it() {
        for (release, place) in [
            ("1.14.5", "elixir/1-14/rebar3"),
            ("1.18.3", "elixir/1-18/rebar3"),
            ("1.18.4", "elixir/1-18-otp-27/rebar3"),
            ("1.19.0-rc.0", "elixir/1-19-otp-27/rebar3"),
        ] {
            assert_eq!(rebar_place(release, "27"), Path::new(place), "{release}");
        }
        let (_tmp, dir) = place();
        for (release, own, other) in [
            ("1.18.3", "1-18", "1-18-otp-27"),
            ("1.18.4", "1-18-otp-27", "1-18"),
        ] {
            let at = dir.join(release);
            let listed = fake_toolchain(&at, release, "27");
            let rebar = |name: &str| at.join("mix/elixir").join(name).join("rebar3");
            script(&rebar(own), "echo own");
            // Beside another's, its own is taken.
            script(&rebar(other), "echo other");
            let found = probe(&listed).unwrap();
            assert_eq!(Some(found.rebar), digest(&rebar(own)));
            std::fs::remove_file(rebar(own)).unwrap();
            let why = probe(&listed).unwrap_err();
            assert!(why.contains(&format!("elixir/{own}/rebar3")), "{why}");
            assert!(why.contains("mix local.rebar"), "{why}");
        }
    }

    /// What Mix answers, as a line of a script.
    fn answers(rebar: &Path, hex: &str) -> String {
        format!("echo rebar={}; echo hex={hex}", rebar.display())
    }

    #[test]
    fn a_toolchain_is_tried_with_mix_s_own_answer_and_a_small_project() {
        let (_tmp, dir) = place();
        let listed = fake_toolchain(&dir, "1.18.4", "27");
        let found = probe(&listed).unwrap();
        let rebar = dir.join("mix/elixir/1-18-otp-27/rebar3");
        let mut tries = 0;
        let mut attempt = |body: String| {
            tries += 1;
            let work = dir.join(format!("work{tries}"));
            std::fs::create_dir(&work).unwrap();
            script(&listed.path, &body);
            (try_out(&found, &work), work)
        };
        let does = |answer: &str, compile: &str| {
            format!("case \"$*\" in *--no-mix-exs*) ls; {answer};; *) {compile};; esac")
        };
        let good = answers(&rebar, "2.8.0");
        let (tried, work) = attempt(does(
            &good,
            "test -f mix.exs && test -f lib/sample.ex || exit 8\n\
             echo \"$MIX_ENV $HEX_OFFLINE $HOME $PATH $*\" >> ran",
        ));
        tried.unwrap();
        let line = |command: &str| {
            format!(
                "prod 1 {w} {d}/elixir/bin:{d}/erlang/bin:/usr/bin:/bin -S mix {command}\n",
                w = work.display(),
                d = dir.display()
            )
        };
        assert_eq!(
            std::fs::read_to_string(work.join("project/ran")).unwrap(),
            line("deps.compile") + &line("compile --no-deps-check")
        );
        // Mix uses another Rebar, another Hex or none.
        let mut refused = |answer: &str, compile: &str, parts: &[&str]| {
            let why = attempt(does(answer, compile)).0.unwrap_err();
            for part in parts {
                assert!(why.contains(part), "`{part}` is not in: {why}");
            }
        };
        let elsewhere = dir.join("mix/elixir/1-18/rebar3");
        refused(
            &answers(&elsewhere, "2.8.0"),
            "true",
            &["elixir/1-18/rebar3", "mix local.rebar"],
        );
        refused(&answers(&rebar, "2.0.0"), "true", &["2.0.0", "2.8.0"]);
        refused(
            &answers(&rebar, "none"),
            "true",
            &["`none`", "mix local.hex"],
        );
        refused("true", "true", &["does not say"]);
        // Its last words are given.
        refused(
            &good,
            "echo 'cannot load crypto' >&2; exit 1",
            &["mix deps.compile", "cannot load crypto"],
        );
        refused(
            &good,
            "echo 'lib file public_key/include/public_key.hrl could not be found' >&2; exit 1",
            &["header files", "erlang-dev"],
        );
    }
}
