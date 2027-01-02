//! `openseat-hub detect-interpreters`: finds the Python, R, Rust and Elixir
//! installations of the host and prints them as configuration to paste.
//! The Hub never scans at start: the operator decides what is listed.

use openseat_exec::env::{elixir_toolchain, toolchain};
use openseat_types::config::ElixirInterpreter;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Where interpreters are looked for besides the `PATH`.
const EXTRA_DIRS: &[&str] = &[
    "/usr/local/bin",
    "/usr/bin",
    "/opt/python",
    "/opt/R",
    "/usr/lib/R/bin",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub version: String,
    pub path: PathBuf,
}

fn is_python_name(name: &str) -> bool {
    name == "python3"
        || name
            .strip_prefix("python3.")
            .is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()))
}

/// The directories to look in: the `PATH`, the usual places, and one
/// level below `/opt/python` and `/opt/R` (`/opt/python/3.13.1/bin`).
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    for extra in EXTRA_DIRS {
        let extra = Path::new(extra);
        dirs.push(extra.to_owned());
        if let Ok(entries) = std::fs::read_dir(extra) {
            dirs.extend(entries.flatten().map(|e| e.path().join("bin")));
        }
    }
    dirs
}

fn run(program: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr)
    })
}

/// The first word that looks like a version: `4.5.1` in `R version 4.5.1`.
pub fn version_in(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|word| {
            word.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && word.contains('.')
                && word.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
        .map(str::to_owned)
}

/// The interpreters in `dirs`: one per version, the first found.
pub fn detect_in(dirs: &[PathBuf]) -> (Vec<Found>, Vec<Found>) {
    let mut python: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut r: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        names.sort();
        for path in names {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !path.is_absolute() || !path.is_file() {
                continue;
            }
            if is_python_name(name) {
                let version = run(
                    &path,
                    &["-c", "import platform; print(platform.python_version())"],
                )
                .and_then(|text| version_in(&text));
                if let Some(version) = version {
                    python.entry(version).or_insert(path);
                }
            } else if name == "R"
                && let Some(version) = run(&path, &["--version"]).and_then(|t| version_in(&t))
            {
                r.entry(version).or_insert(path);
            }
        }
    }
    let list = |found: BTreeMap<String, PathBuf>| {
        found
            .into_iter()
            .map(|(version, path)| Found { version, path })
            .collect()
    };
    (list(python), list(r))
}

fn quoted(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// What a scan of a rustup home found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RustScan {
    /// One entry per version, sorted by version.
    pub found: Vec<Found>,
    /// Toolchains that were not run or not listed, each with the reason.
    pub skipped: Vec<String>,
}

/// The Rust toolchains of a rustup home: for each
/// `toolchains/<name>/bin/cargo` with `rustc` beside it, one entry when
/// [`toolchain::probe`] accepts it. Its version is the release (`1.97.0`),
/// or `beta` or `nightly-YYYY-MM-DD` for a toolchain of that channel.
///
/// A toolchain is run only when its `cargo`, its `rustc`, its `lib` (which
/// must hold `rustlib`) and every directory above their real places are
/// owned by root or by the user who runs this command, and none of them can
/// be written by the group or others (a sticky directory
/// such as `/tmp` is let through). So a user's toolchain is never run by
/// root, and nobody else's files are run by anybody. The rest are listed in
/// `skipped`, as are toolchains whose version `[[interpreters.rust]]` would
/// refuse. A relative home is not scanned.
pub fn rust_toolchains_in(rustup_home: &Path) -> RustScan {
    let mut scan = RustScan::default();
    if !rustup_home.is_absolute() {
        return scan;
    }
    let me = rustix::process::geteuid().as_raw();
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(rustup_home.join("toolchains")) else {
        return scan;
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        let cargo = dir.join("bin/cargo");
        let rustc = dir.join("bin/rustc");
        if !cargo.is_file() || !rustc.is_file() {
            continue;
        }
        // Resolve once, then check, run and list this same real path, so a
        // link changed after the check cannot send the run elsewhere.
        let checked = real_toolchain(&cargo, &rustc).and_then(|(cargo, rustc, root)| {
            trusted(&cargo, me)?;
            trusted(&rustc, me)?;
            trusted_library(&root, me)?;
            Ok(cargo)
        });
        let cargo = match checked {
            Ok(cargo) => cargo,
            Err(why) => {
                scan.skipped
                    .push(format!("{}: not run, {why}", dir.display()));
                continue;
            }
        };
        let Ok(probed) = toolchain::probe(&cargo) else {
            continue;
        };
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let version = channel_version(name).unwrap_or(probed.release);
        if !openseat_types::config::is_rust_version(&version) {
            scan.skipped.push(format!(
                "{}: not listed, its version `{version}` is not one that [[interpreters.rust]] takes",
                dir.display()
            ));
            continue;
        }
        found.entry(version).or_insert(cargo);
    }
    scan.found = found
        .into_iter()
        .map(|(version, path)| Found { version, path })
        .collect();
    scan
}

/// The real places of `cargo` and `rustc` and of the toolchain's root. The
/// two programs must be in one directory, `<root>/bin`.
fn real_toolchain(
    cargo: &Path,
    rustc: &Path,
) -> std::result::Result<(PathBuf, PathBuf, PathBuf), String> {
    let real = |path: &Path| {
        std::fs::canonicalize(path).map_err(|e| format!("{}: {}", path.display(), e.kind()))
    };
    let (cargo, rustc) = (real(cargo)?, real(rustc)?);
    let bin = cargo.parent().ok_or("`cargo` has no directory")?;
    if rustc.parent() != Some(bin) {
        return Err("`cargo` and `rustc` are not in one directory".to_owned());
    }
    let root = bin.parent().ok_or("`bin` has no directory")?.to_path_buf();
    Ok((cargo, rustc, root))
}

/// The checks on a toolchain's library, as the helper makes them: `<root>/lib`
/// is a directory with `rustlib` in it, it is looked at by its real place, and
/// so is each shared library in it (`*.so`, `*.so.*`): the compiler loads
/// `librustc_driver`, `libstd`, `libLLVM` and others from there.
fn trusted_library(root: &Path, me: u32) -> std::result::Result<(), String> {
    let real = |path: &Path| {
        std::fs::canonicalize(path).map_err(|e| format!("{}: {}", path.display(), e.kind()))
    };
    let lib = real(&root.join("lib"))?;
    trusted(&lib, me)?;
    let rustlib =
        real(&lib.join("rustlib")).map_err(|_| format!("`{}` has no `rustlib`", lib.display()))?;
    if !rustlib.is_dir() {
        return Err(format!("`{}` is not a directory", rustlib.display()));
    }
    trusted(&rustlib, me)?;
    let entries =
        std::fs::read_dir(&lib).map_err(|e| format!("{}: {}", lib.display(), e.kind()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".so") || name.contains(".so.") {
            trusted(&real(&entry.path())?, me)?;
        }
    }
    Ok(())
}

/// Whether `real`, a real path, and every directory above it is owned by
/// root or `me` and cannot be written by the group or others.
fn trusted(real: &Path, me: u32) -> std::result::Result<(), String> {
    let mut at: Option<&Path> = Some(real);
    while let Some(entry) = at {
        let meta =
            std::fs::metadata(entry).map_err(|e| format!("{}: {}", entry.display(), e.kind()))?;
        only_ours(entry, &meta, me)?;
        at = entry.parent();
    }
    Ok(())
}

/// Whether one entry is owned by root or `me` and cannot be written by the
/// group or others.
fn only_ours(entry: &Path, meta: &std::fs::Metadata, me: u32) -> std::result::Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if meta.uid() != 0 && meta.uid() != me {
        return Err(format!("`{}` belongs to another user", entry.display()));
    }
    let writable = meta.mode() & 0o022 != 0;
    let sticky_dir = meta.is_dir() && meta.mode() & 0o1000 != 0;
    if writable && !sticky_dir {
        return Err(format!(
            "`{}` can be written by its group or others",
            entry.display()
        ));
    }
    Ok(())
}

/// [`trusted`], and the same of everything in the directory `real`. A link
/// in it is looked at where it points; one that points nowhere runs nothing.
fn trusted_tree(real: &Path, me: u32) -> std::result::Result<(), String> {
    trusted(real, me)?;
    let mut dirs = vec![real.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let unread = |e: std::io::Error| format!("{}: {}", dir.display(), e.kind());
        for entry in std::fs::read_dir(&dir).map_err(unread)? {
            let path = entry.map_err(unread)?.path();
            let meta = std::fs::symlink_metadata(&path).map_err(unread)?;
            if meta.is_symlink() {
                if let Ok(target) = std::fs::canonicalize(&path) {
                    trusted(&target, me)?;
                }
                continue;
            }
            only_ours(&path, &meta, me)?;
            if meta.is_dir() {
                dirs.push(path);
            }
        }
    }
    Ok(())
}

/// What a scan for Elixir found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ElixirScan {
    /// One entry per version, sorted by version.
    pub found: Vec<ElixirInterpreter>,
    /// Installations that were not run or not listed, each with the reason.
    pub skipped: Vec<String>,
}

/// The Elixir toolchains beneath `root`, which is `/` but in a test: each
/// `bin/elixir` in `/usr`, `/usr/local`, and up to two levels below `/opt`,
/// with the first Erlang and `MIX_HOME` of those places it works with.
///
/// As for Rust, an installation is run only when root or the user who runs
/// this command owns all of it and nobody else can write to it, and what is
/// checked, run and listed is its real place. Nothing more is begun after
/// [`ELIXIR_SEARCH_LIMIT`].
pub fn elixir_toolchains_in(root: &Path) -> ElixirScan {
    elixir_toolchains_within(root, ELIXIR_SEARCH_LIMIT)
}

/// How long the search for Elixir begins further installations and probes.
const ELIXIR_SEARCH_LIMIT: Duration = Duration::from_secs(60);

fn elixir_toolchains_within(root: &Path, limit: Duration) -> ElixirScan {
    let started = Instant::now();
    let late = || started.elapsed() >= limit;
    let too_late = format!(
        "the search took longer than {} seconds; list it by hand",
        limit.as_secs()
    );
    let mut scan = ElixirScan::default();
    let me = rustix::process::geteuid().as_raw();
    let mut places: Vec<PathBuf> = [
        "usr",
        "usr/local",
        "usr/lib/elixir",
        "usr/lib/erlang",
        "usr/lib/mix",
        "usr/local/lib/mix",
    ]
    .iter()
    .map(|at| root.join(at))
    .collect();
    for dir in directories_in(&root.join("opt")) {
        let below = directories_in(&dir);
        places.push(dir);
        places.extend(below);
    }
    let elixirs = installations(&places, "elixir");
    if elixirs.is_empty() {
        return scan;
    }
    let mut usable = |what: &str, dirs: Vec<PathBuf>| -> Vec<PathBuf> {
        dirs.into_iter()
            .filter(|dir| {
                let trusted = if late() {
                    Err(too_late.clone())
                } else {
                    trusted_tree(dir, me)
                };
                if let Err(why) = &trusted {
                    let dir = dir.display();
                    scan.skipped.push(format!("{dir}: {what}, not used: {why}"));
                }
                trusted.is_ok()
            })
            .collect()
    };
    let elixirs = usable("an Elixir", elixirs);
    // The newest first, as far as the directories' names tell.
    let mut erlangs = usable("an Erlang", installations(&places, "erl"));
    erlangs.sort_by(|a, b| b.cmp(a));
    let mix_homes = usable(
        "a MIX_HOME",
        real_places(places.iter().filter(|dir| is_mix_home(dir))),
    );
    let mut found: BTreeMap<String, ElixirInterpreter> = BTreeMap::new();
    for dir in elixirs {
        let shown = dir.display();
        let mut refused: Vec<String> = Vec::new();
        let mut probed = None;
        for (erlang, mix_home) in erlangs
            .iter()
            .flat_map(|erlang| mix_homes.iter().map(move |mix_home| (erlang, mix_home)))
        {
            if late() {
                refused.push(too_late.clone());
                break;
            }
            let mut entry = ElixirInterpreter {
                version: String::new(),
                path: dir.join("bin/elixir"),
                erlang: erlang.clone(),
                mix_home: mix_home.clone(),
            };
            match elixir_toolchain::probe(&entry) {
                Ok(found) => {
                    entry.version = found.release;
                    probed = Some(entry);
                    break;
                }
                Err(why) => refused.push(format!(
                    "with the Erlang {} and the MIX_HOME {}: {why}",
                    erlang.display(),
                    mix_home.display()
                )),
            }
        }
        match probed {
            Some(entry) if openseat_types::config::is_elixir_version(&entry.version) => {
                found.entry(entry.version.clone()).or_insert(entry);
            }
            Some(entry) => scan.skipped.push(format!(
                "{shown}: not listed, its version `{}` is not one that [[interpreters.elixir]] takes",
                entry.version
            )),
            None => {
                if erlangs.is_empty() {
                    refused.push("no Erlang to use was found in /usr or /opt".to_owned());
                } else if mix_homes.is_empty() {
                    refused.push(
                        "no MIX_HOME with Hex and Rebar to use was found in /opt; make one as \
                         docs/configuration.md says"
                            .to_owned(),
                    );
                }
                let lines = refused
                    .iter()
                    .map(|why| format!("{shown}: not listed, {why}"));
                scan.skipped.extend(lines);
            }
        }
    }
    scan.found = found.into_values().collect();
    scan
}

/// Whether `dir` is a `MIX_HOME`: it has Hex or a Rebar. One that lacks
/// either is probed all the same, to name what lacks.
fn is_mix_home(dir: &Path) -> bool {
    let is_hex = |archive: &PathBuf| {
        let name = archive.file_name().unwrap_or_default();
        name.to_string_lossy().starts_with("hex-")
    };
    directories_in(&dir.join("archives")).iter().any(is_hex)
        || directories_in(&dir.join("elixir"))
            .iter()
            .any(|minor| minor.join("rebar3").is_file())
}

fn directories_in(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    found.sort();
    found
}

/// The real places, each once, in the order given.
fn real_places<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for real in paths.filter_map(|path| std::fs::canonicalize(path).ok()) {
        if !found.contains(&real) {
            found.push(real);
        }
    }
    found
}

/// The real directories above `bin/<program>` of `places`.
fn installations(places: &[PathBuf], program: &str) -> Vec<PathBuf> {
    let programs: Vec<PathBuf> = places
        .iter()
        .map(|dir| dir.join("bin").join(program))
        .collect();
    let above: Vec<PathBuf> = real_places(programs.iter())
        .iter()
        .filter(|real| real.is_file() && real.ends_with(Path::new("bin").join(program)))
        .filter_map(|real| Some(real.parent()?.parent()?.to_path_buf()))
        .collect();
    above
}

/// The `[[interpreters.elixir]]` tables for what was found.
pub fn elixir_to_toml(found: &[ElixirInterpreter]) -> String {
    found
        .iter()
        .map(|entry| {
            let path = |path: &Path| quoted(&path.to_string_lossy());
            format!(
                "[[interpreters.elixir]]\nversion = {}\npath = {}\nerlang = {}\nmix_home = {}\n\n",
                quoted(&entry.version),
                path(&entry.path),
                path(&entry.erlang),
                path(&entry.mix_home)
            )
        })
        .collect()
}

/// `beta` for `beta-x86_64-unknown-linux-gnu`, and `nightly-2026-11-01` for
/// `nightly-2026-11-01-x86_64-unknown-linux-gnu`.
fn channel_version(name: &str) -> Option<String> {
    if name == "beta" || name.starts_with("beta-") {
        return Some("beta".to_owned());
    }
    let date = name.strip_prefix("nightly-")?;
    let date = date.get(..10)?;
    let shaped = date.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        _ => b.is_ascii_digit(),
    });
    shaped.then(|| format!("nightly-{date}"))
}

/// The `[[interpreters.*]]` tables for what was found.
pub fn to_toml(python: &[Found], r: &[Found], rust: &[Found]) -> String {
    let mut out = String::new();
    for (kind, list) in [("python", python), ("r", r), ("rust", rust)] {
        if kind == "rust" && rust.iter().any(|f| in_a_home(&f.path)) {
            out.push_str(RUST_HOME_NOTE);
        }
        for found in list {
            out.push_str(&format!(
                "[[interpreters.{kind}]]\nversion = {}\npath = {}\n\n",
                quoted(&found.version),
                quoted(&found.path.to_string_lossy())
            ));
        }
    }
    out
}

/// Printed before the Rust entries when one lies under a home directory.
const RUST_HOME_NOTE: &str =
    "# A build unit cannot read a home directory; copy the toolchain to /opt and name it there.\n";

fn in_a_home(path: &Path) -> bool {
    path.starts_with("/home") || path.starts_with("/root")
}

/// What the command prints.
pub fn run_command() -> String {
    let (python, r) = detect_in(&search_dirs());
    let scan = rustup_home()
        .map(|home| rust_toolchains_in(&home))
        .unwrap_or_default();
    let rust = scan.found;
    let elixir = elixir_toolchains_in(Path::new("/"));
    if python.is_empty()
        && r.is_empty()
        && rust.is_empty()
        && scan.skipped.is_empty()
        && elixir == ElixirScan::default()
    {
        return "# No Python, R, Rust or Elixir interpreter was found on the PATH or in the usual places.\n\
                # Install one, then list it in hub.toml:\n\
                #\n\
                # [[interpreters.python]]\n\
                # version = \"3.13\"\n\
                # path = \"/usr/bin/python3.13\"\n"
            .to_owned();
    }
    let mut out = format!(
        "# Paste into hub.toml, and remove what publishers should not use.\n\n{}{}",
        to_toml(&python, &r, &rust),
        elixir_to_toml(&elixir.found)
    );
    for line in &scan.skipped {
        out.push_str(&format!("# Rust toolchain {line}\n"));
    }
    for line in &elixir.skipped {
        out.push_str(&format!("# Elixir: {line}\n"));
    }
    if !r.is_empty() {
        out.push_str(R_REPOSITORY_NOTE);
    }
    out
}

/// `$RUSTUP_HOME`, else `$HOME/.rustup`. `None` when the one that applies
/// is empty or not an absolute path: nothing is scanned then.
fn rustup_home() -> Option<PathBuf> {
    rustup_home_of(std::env::var_os("RUSTUP_HOME"), std::env::var_os("HOME"))
}

fn rustup_home_of(
    rustup_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let absolute = |text: std::ffi::OsString| {
        let path = PathBuf::from(text);
        path.is_absolute().then_some(path)
    };
    match rustup_home {
        Some(set) => absolute(set),
        None => absolute(home?).map(|home| home.join(".rustup")),
    }
}

/// Printed when R is found: R content also needs a repository, and that
/// setting has no default.
pub const R_REPOSITORY_NOTE: &str = "\
# R content also needs a package repository, which has no default. Set it,
# and allow its host, for example:
#
# [repositories]
# r = \"https://<a CRAN-like repository>\"
# allowed_hosts = [\"pypi.org\", \"files.pythonhosted.org\", \"<its host>\"]
#
# `Rscript` must be in the same directory as each `R` listed above.
";

/// `openseat-hub detect-interpreters --image <name>` (§4, piece 4.3-I):
/// a container of the Hub, in the image of the `[[images]]` entry `name`
/// of the configuration's `podman` backend, tries the usual interpreters
/// and tools; what ran is printed as a starting list for the entry. As
/// `check`, it establishes the backend under its own label and stores
/// nothing. R is said, and not listed: the Hub does not run R on a
/// `podman` backend yet (C108).
pub async fn in_image(config_path: &Path, name: &str) -> Result<String, String> {
    use openseat_exec::backend::Backend;
    let config = crate::config::load(config_path)?;
    crate::listener::install_crypto_provider();
    // The entry of the kind with images: the one with its settings.
    let Some(entry) = config
        .backends
        .iter()
        .find(|b| b.podman_settings().is_some())
    else {
        return Err(
            "the configuration has no backend of kind `podman`: `--image` looks inside an image \
             of one. Without `--image`, the command looks at this host"
                .to_owned(),
        );
    };
    let Some(image) = config.images.iter().find(|i| i.name == name) else {
        let names: Vec<&str> = config.images.iter().map(|i| i.name.as_str()).collect();
        return Err(format!(
            "no `[[images]]` entry is named `{}`; the entries are: {}. Add the entry with its \
             `name` and `reference` first",
            name.escape_default(),
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        ));
    };
    let (records, _, _) = crate::check::records_for_check(&config).await;
    let builds = crate::config::build_settings(&config);
    let slots = openseat_exec::env::BuildSlots::for_settings(&builds);
    let settings = openseat_exec::kinds::podman_settings(
        &config,
        entry,
        &crate::config::layout(&config),
        builds,
        &slots,
        true,
        crate::config::deploy_config(&config).runs.log_limit,
    )?;
    let backend = openseat_exec::podman::PodmanBackend::installed(settings, records);
    backend.establish().await.map_err(|e| {
        format!(
            "the backend `{}` cannot be used: {} ({}). `openseat-hub check` says more",
            entry.name,
            e.message,
            e.code.as_str()
        )
    })?;
    let (id, found) = backend
        .detect_in_image(name)
        .await
        .map_err(|e| format!("{} ({})", e.message, e.code.as_str()))?;
    Ok(image_toml(name, &image.reference, &id, &found))
}

/// What `detect-interpreters --image` prints for what it found.
pub fn image_toml(
    name: &str,
    reference: &str,
    id: &str,
    found: &openseat_exec::podman::images::Detected,
) -> String {
    let mut out = format!(
        "# Found in the image `{name}` ({reference}, id {}) by a container of the Hub,\n\
         # which tried the usual paths. Put what fits into its [[images]] entry, and\n\
         # remove what publishers should not use.\n",
        &id[..id.len().min(12)]
    );
    if found.python.is_empty() {
        out.push_str("# No Python interpreter was found in the usual paths.\n");
    } else {
        let list: Vec<String> = found
            .python
            .iter()
            .map(|(version, path)| {
                format!(
                    "{{ version = {}, path = {} }}",
                    quoted(version),
                    quoted(path)
                )
            })
            .collect();
        out.push_str(&format!("python = [{}]\n", list.join(", ")));
    }
    if found.tools.is_empty() {
        out.push_str(
            "# No uv was found: a Python environment on this backend needs the tool `uv`.\n\
             # Add it to the image, for example in /opt/uv.\n",
        );
    } else {
        let list: Vec<String> = found
            .tools
            .iter()
            .map(|(tool, dir)| format!("{tool} = {}", quoted(&dir.to_string_lossy())))
            .collect();
        out.push_str(&format!("tools = {{ {} }}\n", list.join(", ")));
    }
    for (version, path) in &found.r {
        out.push_str(&format!(
            "# Found R {version} at {path}, which is not listed: the Hub does not run R on a\n\
             # `podman` backend in this release (an R bundle is `backend.image_unusable`).\n"
        ));
    }
    for (version, path) in &found.rust {
        out.push_str(&format!(
            "# Found Rust {version} at {path}, which is not listed: the Hub does not build\n\
             # Rust on a `podman` backend in this release.\n"
        ));
    }
    for path in &found.rustups {
        out.push_str(&format!(
            "# {path} is a rustup proxy, not a toolchain's own cargo. The toolchains' own are\n\
             # usually below /usr/local/rustup/toolchains, in <toolchain>/bin/cargo.\n"
        ));
    }
    if let Some(why) = &found.rust_unknown {
        // One line, whatever the runtime said.
        let why: String = why.escape_debug().take(300).collect();
        out.push_str(&format!(
            "# It is not known which Rust toolchains it has: {why}.\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// [4.3-I] `detect-interpreters --image` prints the entry's lines
    /// for what ran, says R and refuses to list it (C108), and says when
    /// no uv was found.
    #[test]
    fn what_is_found_in_an_image_is_printed_as_its_entry() {
        use openseat_exec::podman::images::Detected;
        let found = Detected {
            python: vec![("3.12".into(), "/usr/local/bin/python3.12".into())],
            r: vec![("4.4".into(), "/usr/bin/R".into())],
            tools: BTreeMap::from([("uv".to_owned(), PathBuf::from("/opt/uv"))]),
            rust: vec![("1.97.0".into(), "/opt/rust/bin/cargo".into())],
            rustups: vec!["/usr/local/cargo/bin/cargo".into()],
            rust_unknown: None,
        };
        let id = "a".repeat(64);
        let text = image_toml("default", "localhost/py:1", &id, &found);
        assert!(text.contains("id aaaaaaaaaaaa)"), "{text}");
        assert!(
            text.contains(
                "python = [{ version = \"3.12\", path = \"/usr/local/bin/python3.12\" }]\n"
            ),
            "{text}"
        );
        assert!(text.contains("tools = { uv = \"/opt/uv\" }\n"), "{text}");
        assert!(
            text.contains("Found R 4.4 at /usr/bin/R, which is not listed"),
            "{text}"
        );
        // A toolchain is said and not offered, as R, and rustup's is named.
        assert!(
            text.contains("# Found Rust 1.97.0 at /opt/rust/bin/cargo, which is not listed"),
            "{text}"
        );
        assert!(
            text.contains("# /usr/local/cargo/bin/cargo is a rustup proxy"),
            "{text}"
        );
        let unknown = Detected {
            rust_unknown: Some("line\nnext = 1".into()),
            ..Detected::default()
        };
        let said = image_toml("x", "localhost/x:1", &id, &unknown);
        assert!(said.lines().all(|l| l.starts_with('#')), "{said}");
        // What is not a comment parses as the entry's keys.
        let keys: String = text
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| format!("{l}\n"))
            .collect();
        let table: toml::Table = toml::from_str(&keys).unwrap();
        assert!(table.contains_key("python") && table.contains_key("tools"));
        let none = image_toml("bare", "localhost/bare:1", &id, &Detected::default());
        assert!(none.contains("No Python interpreter"), "{none}");
        assert!(none.contains("No uv was found"), "{none}");
    }

    #[test]
    fn interpreters_are_found_by_name_and_listed_once_per_version() {
        let dir = tempfile::tempdir().unwrap();
        script(dir.path(), "python3", "echo 3.13.1");
        script(dir.path(), "python3.13", "echo 3.13.1");
        script(dir.path(), "python3.12", "echo 3.12.9");
        script(dir.path(), "python3-config", "echo 9.9.9");
        script(dir.path(), "pythonw", "echo 9.9.9");
        script(
            dir.path(),
            "R",
            "echo 'R version 4.5.1 (2025-06-13) -- \"Great Square Root\"'",
        );
        script(dir.path(), "broken", "exit 1");
        let (python, r) = detect_in(&[dir.path().to_owned(), dir.path().join("absent")]);
        let versions: Vec<&str> = python.iter().map(|f| f.version.as_str()).collect();
        assert_eq!(versions, ["3.12.9", "3.13.1"]);
        // The first name in order stands for the version.
        assert_eq!(python[1].path, dir.path().join("python3"));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].version, "4.5.1");
    }

    #[test]
    fn the_output_is_configuration_the_hub_accepts() {
        let python = [Found {
            version: "3.13.1".into(),
            path: "/opt/py \"x\"/bin/python3".into(),
        }];
        let r = [Found {
            version: "4.5.1".into(),
            path: "/usr/bin/R".into(),
        }];
        let text = format!(
            "[server]\nhub_host = \"hub.example.com\"\n[content]\nmode = \"subdomain\"\n\
             domain = \"apps.example.com\"\n{}",
            to_toml(&python, &r, &[])
        );
        let config = openseat_types::config::HubConfig::parse(&text).unwrap();
        assert_eq!(config.interpreters.python[0].version, "3.13.1");
        assert_eq!(
            config.interpreters.python[0].path,
            PathBuf::from("/opt/py \"x\"/bin/python3")
        );
        assert_eq!(config.interpreters.r[0].path, PathBuf::from("/usr/bin/R"));
    }

    #[test]
    fn rust_toolchains_under_a_rustup_home_are_printed_by_their_own_cargo() {
        let home = tempfile::tempdir().unwrap();
        let fake = |name: &str, release: &str| {
            mkdirs(home.path(), &["toolchains", name, "lib", "rustlib"]);
            let bin = mkdirs(home.path(), &["toolchains", name, "bin"]);
            script(
                &bin,
                "cargo",
                &format!("echo 'cargo {release} (abc 2026-10-01)'"),
            );
            script(
                &bin,
                "rustc",
                &format!(
                    "printf 'rustc {release}\\ncommit-hash: abc123def\\nhost: x86_64-unknown-linux-gnu\\nrelease: {release}\\n'"
                ),
            );
        };
        fake("1.97.0-x86_64-unknown-linux-gnu", "1.97.0");
        fake(
            "nightly-2026-11-01-x86_64-unknown-linux-gnu",
            "1.99.0-nightly",
        );
        // A second toolchain of the same release is listed once.
        fake("stable-x86_64-unknown-linux-gnu", "1.97.0");
        // The proxies: one program under many names.
        let proxy = mkdirs(home.path(), &["bin"]);
        script(&proxy, "rustup", "echo proxy");
        for name in ["cargo", "rustc"] {
            std::fs::hard_link(proxy.join("rustup"), proxy.join(name)).unwrap();
        }
        // A toolchain directory whose proxy is linked in.
        mkdirs(home.path(), &["toolchains", "broken", "lib", "rustlib"]);
        let bad = mkdirs(home.path(), &["toolchains", "broken", "bin"]);
        for name in ["cargo", "rustc"] {
            std::fs::hard_link(proxy.join("rustup"), bad.join(name)).unwrap();
        }
        let scan = rust_toolchains_in(home.path());
        assert!(scan.skipped.is_empty(), "{:?}", scan.skipped);
        let found = scan.found;
        let versions: Vec<&str> = found.iter().map(|f| f.version.as_str()).collect();
        assert_eq!(versions, ["1.97.0", "nightly-2026-11-01"]);
        assert!(found[0].path.ends_with("bin/cargo"));
        assert!(
            found[1].path.starts_with(
                home.path()
                    .join("toolchains/nightly-2026-11-01-x86_64-unknown-linux-gnu")
            )
        );
        assert_eq!(
            rust_toolchains_in(&home.path().join("absent")),
            RustScan::default()
        );

        let text = format!(
            "[server]\nhub_host = \"hub.example.com\"\n[content]\nmode = \"subdomain\"\n\
             domain = \"apps.example.com\"\n{}",
            to_toml(&[], &[], &found)
        );
        let config = openseat_types::config::HubConfig::parse(&text).unwrap();
        assert_eq!(config.interpreters.rust.len(), 2);
        assert_eq!(config.interpreters.rust[1].version, "nightly-2026-11-01");
        assert!(!text.contains("copy the toolchain"));

        // A path under a home directory carries the note.
        let in_home = [Found {
            version: "1.97.0".into(),
            path: "/home/build/.rustup/toolchains/x/bin/cargo".into(),
        }];
        let text = to_toml(&[], &[], &in_home);
        assert!(text.starts_with(RUST_HOME_NOTE), "{text}");
        assert!(text.contains("[[interpreters.rust]]"));
    }

    /// Directories `dir/<names>` with the mode 0755, whatever the umask.
    fn mkdirs(dir: &Path, names: &[&str]) -> PathBuf {
        let mut at = dir.to_path_buf();
        for name in names {
            at.push(name);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        at
    }

    /// A fake toolchain named `name` under `home`.
    fn fake_toolchain(home: &Path, name: &str, release: &str) -> PathBuf {
        mkdirs(home, &["toolchains", name, "lib", "rustlib"]);
        let bin = mkdirs(home, &["toolchains", name, "bin"]);
        script(
            &bin,
            "cargo",
            &format!("echo 'cargo {release} (abc 2026-10-01)'"),
        );
        script(
            &bin,
            "rustc",
            &format!(
                "printf 'rustc {release}\\ncommit-hash: abc123def\\nhost: x86_64-unknown-linux-gnu\\nrelease: {release}\\n'"
            ),
        );
        bin
    }

    /// An Elixir of scripts in `<root>/<at>`.
    fn fake_elixir(root: &Path, at: &str, release: &str) -> PathBuf {
        let mut names: Vec<&str> = at.split('/').collect();
        names.push("bin");
        let bin = mkdirs(root, &names);
        script(
            &bin,
            "elixir",
            &format!(
                "printf 'Erlang/OTP 27 [erts-15]\\n\\nElixir {release} (compiled with Erlang/OTP 27)\\n'"
            ),
        );
        script(&bin, "mix", "exit 1");
        std::fs::create_dir_all(bin.with_file_name("lib")).unwrap();
        bin.join("elixir")
    }

    fn fake_erlang(root: &Path, at: &str) {
        let mut names: Vec<&str> = at.split('/').collect();
        names.push("bin");
        let bin = mkdirs(root, &names);
        script(&bin, "erl", "exit 1");
        std::fs::create_dir_all(bin.with_file_name("lib")).unwrap();
    }

    /// A `MIX_HOME` with Hex and the Rebar of 1.18 and 1.17.
    fn fake_mix_home(root: &Path, at: &str) {
        let with = |more: &[&str]| {
            let mut names: Vec<&str> = at.split('/').collect();
            names.extend(more);
            mkdirs(root, &names)
        };
        with(&["archives", "hex-2.8.0", "hex-2.8.0", "ebin"]);
        for minor in ["1-17", "1-18-otp-27"] {
            script(&with(&["elixir", minor]), "rebar3", "exit 1");
        }
    }

    #[test]
    fn detect_interpreters_finds_elixir_in_opt_and_usr() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        assert_eq!(elixir_toolchains_in(&root), ElixirScan::default());
        // In `/opt`, one directory for each version.
        fake_elixir(&root, "opt/elixir/1.17.3", "1.17.3");
        fake_erlang(&root, "opt/erlang/27.3.4");
        fake_mix_home(&root, "opt/elixir/mix");
        // As a distribution installs it: links into `/usr/lib`.
        fake_elixir(&root, "usr/lib/elixir", "1.18.4");
        let bin = mkdirs(&root, &["usr", "bin"]);
        symlink("../lib/elixir/bin/elixir", bin.join("elixir")).unwrap();
        let scan = elixir_toolchains_in(&root);
        assert!(scan.skipped.is_empty(), "{scan:?}");
        let versions: Vec<&str> = scan.found.iter().map(|f| f.version.as_str()).collect();
        assert_eq!(versions, ["1.17.3", "1.18.4"]);
        assert_eq!(
            scan.found[0].path,
            root.join("opt/elixir/1.17.3/bin/elixir")
        );
        assert_eq!(scan.found[1].path, root.join("usr/lib/elixir/bin/elixir"));
        assert_eq!(scan.found[1].erlang, root.join("opt/erlang/27.3.4"));
        assert_eq!(scan.found[1].mix_home, root.join("opt/elixir/mix"));

        // What is printed is configuration the Hub accepts.
        let text = format!(
            "[server]\nhub_host = \"hub.example.com\"\n[content]\nmode = \"subdomain\"\n\
             domain = \"apps.example.com\"\n{}",
            elixir_to_toml(&scan.found)
        );
        let config = openseat_types::config::HubConfig::parse(&text).unwrap();
        assert_eq!(config.interpreters.elixir, scan.found);

        // One that others can write is not run.
        let marker = root.join("ran");
        let own = mkdirs(&root, &["opt", "elixir", "1.17.3", "bin"]);
        script(&own, "elixir", &format!("touch {}", marker.display()));
        std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o775)).unwrap();
        let scan = elixir_toolchains_in(&root);
        assert_eq!(scan.found.len(), 1, "{scan:?}");
        assert!(
            scan.skipped[0].contains("written by its group or others"),
            "{scan:?}"
        );
        assert!(!marker.exists());
        std::fs::remove_dir_all(root.join("opt/elixir/1.17.3")).unwrap();

        // Without Hex it is named with what is missing, and not listed.
        std::fs::remove_dir_all(root.join("opt/elixir/mix/archives")).unwrap();
        let scan = elixir_toolchains_in(&root);
        assert!(scan.found.is_empty(), "{scan:?}");
        assert!(scan.skipped[0].contains("mix local.hex"), "{scan:?}");
        // The reason names the pair it was tried with.
        for part in ["opt/erlang/27.3.4", "opt/elixir/mix"] {
            let part = root.join(part).display().to_string();
            assert!(scan.skipped[0].contains(&part), "{scan:?}");
        }
        // The same without an Erlang and without a MIX_HOME.
        std::fs::remove_dir_all(root.join("opt")).unwrap();
        let scan = elixir_toolchains_in(&root);
        assert!(scan.skipped[0].contains("Erlang"), "{scan:?}");
        fake_erlang(&root, "usr/lib/erlang");
        symlink("../lib/erlang/bin/erl", bin.join("erl")).unwrap();
        let scan = elixir_toolchains_in(&root);
        assert!(scan.skipped[0].contains("MIX_HOME"), "{scan:?}");
        // All in `/usr`.
        fake_mix_home(&root, "usr/lib/mix");
        let scan = elixir_toolchains_in(&root);
        assert_eq!(scan.found.len(), 1, "{scan:?}");
        assert_eq!(scan.found[0].erlang, root.join("usr/lib/erlang"));
    }

    #[test]
    fn a_mix_home_is_known_by_hex_or_rebar() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        mkdirs(&root, &["a", "archives", "phx_new-1.8.19"]);
        assert!(!is_mix_home(&root.join("a")));
        mkdirs(&root, &["a", "archives", "hex-2.8.0"]);
        assert!(is_mix_home(&root.join("a")));
        script(&mkdirs(&root, &["b", "elixir", "1-18"]), "rebar3", "exit 1");
        assert!(is_mix_home(&root.join("b")));

        // One that others can write is named for what it is.
        fake_elixir(&root, "opt/elixir/1.18.4", "1.18.4");
        fake_erlang(&root, "opt/erlang/27.3.4");
        fake_mix_home(&root, "opt/elixir/mix");
        let mix_home = root.join("opt/elixir/mix");
        std::fs::set_permissions(&mix_home, std::fs::Permissions::from_mode(0o777)).unwrap();
        let scan = elixir_toolchains_in(&root);
        let line = format!("{}: a MIX_HOME, not used: ", mix_home.display());
        assert!(scan.skipped[0].starts_with(&line), "{scan:?}");
    }

    #[test]
    fn the_search_for_elixir_ends_in_its_time() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let marker = root.join("ran");
        for n in 1..=3 {
            let elixir = fake_elixir(&root, &format!("opt/elixir/1.18.{n}"), "1.18.0");
            let body = format!("echo ran >> {}; exec sleep 30", marker.display());
            script(elixir.parent().unwrap(), "elixir", &body);
        }
        fake_erlang(&root, "opt/erlang/27.3.4");
        fake_mix_home(&root, "opt/elixir/mix");
        // One is tried to its own limit; no time is left for the others.
        let scan = elixir_toolchains_within(&root, Duration::from_secs(3));
        assert!(scan.found.is_empty(), "{scan:?}");
        assert_eq!(scan.skipped.len(), 3, "{scan:?}");
        assert!(scan.skipped[0].contains("took longer"), "{scan:?}");
        assert!(
            scan.skipped[2].contains("the search took longer"),
            "{scan:?}"
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran\n");
    }

    #[test]
    fn a_toolchain_others_can_write_is_not_run() {
        let home = tempfile::tempdir().unwrap();
        // The marker is written if the toolchain runs.
        let marker = home.path().join("ran");
        let bin = fake_toolchain(home.path(), "1.97.0-x", "1.97.0");
        std::fs::write(
            bin.join("cargo"),
            format!(
                "#!/bin/sh\ntouch {}\necho 'cargo 1.97.0 (a 2026-10-01)'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o775)).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert!(scan.found.is_empty(), "{scan:?}");
        assert!(
            scan.skipped[0].contains("written by its group or others"),
            "{scan:?}"
        );
        assert!(!marker.exists());
        // The same, with the mode fixed: it runs.
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(rust_toolchains_in(home.path()).found.len(), 1);
        // A file of another user is not run either. Skipped when this
        // process may not change owners.
        if std::os::unix::fs::chown(bin.join("cargo"), Some(54321), None).is_ok() {
            let scan = rust_toolchains_in(home.path());
            if rustix::process::geteuid().as_raw() != 54321 {
                assert!(scan.found.is_empty(), "{scan:?}");
                assert!(
                    scan.skipped[0].contains("belongs to another user"),
                    "{scan:?}"
                );
            }
        }
    }

    #[test]
    fn a_link_cannot_send_the_run_to_a_place_that_was_not_checked() {
        let home = tempfile::tempdir().unwrap();
        // A toolchain whose own directories others can write.
        let marker = home.path().join("ran");
        let elsewhere = tempfile::tempdir().unwrap();
        let bin = fake_toolchain(elsewhere.path(), "1.97.0-x", "1.97.0");
        std::fs::write(
            bin.join("cargo"),
            format!(
                "#!/bin/sh\ntouch {}\necho 'cargo 1.97.0 (a 2026-10-01)'\n",
                marker.display()
            ),
        )
        .unwrap();
        let real_root = bin.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o775)).unwrap();
        // The home's own `toolchains` directory holds a link to it.
        mkdirs(home.path(), &["toolchains"]);
        std::os::unix::fs::symlink(&real_root, home.path().join("toolchains/1.97.0-x")).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert!(scan.found.is_empty(), "{scan:?}");
        assert!(scan.skipped[0].contains("written by its group or others"));
        assert!(!marker.exists(), "the toolchain was run");

        // With the real place trusted, what is listed and run is the real
        // path, not the link in the home.
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert_eq!(scan.found.len(), 1, "{scan:?}");
        let real = std::fs::canonicalize(&bin).unwrap().join("cargo");
        assert_eq!(scan.found[0].path, real);
        assert!(!scan.found[0].path.starts_with(home.path()));
    }

    #[test]
    fn a_toolchain_whose_library_others_can_write_is_not_run() {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("ran");
        let bin = fake_toolchain(home.path(), "1.97.0-x", "1.97.0");
        std::fs::write(
            bin.join("cargo"),
            format!(
                "#!/bin/sh\ntouch {}\necho 'cargo 1.97.0 (a 2026-10-01)'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let lib = bin.parent().unwrap().join("lib");
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o777)).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert!(scan.found.is_empty(), "{scan:?}");
        assert!(scan.skipped[0].contains("lib"), "{scan:?}");
        assert!(!marker.exists());
    }

    #[test]
    fn a_library_must_have_rustlib_and_trusted_driver_files() {
        let home = tempfile::tempdir().unwrap();
        let bin = fake_toolchain(home.path(), "1.97.0-x", "1.97.0");
        let lib = bin.parent().unwrap().join("lib");
        assert_eq!(rust_toolchains_in(home.path()).found.len(), 1);
        // A compiler library others can write.
        let driver = lib.join("librustc_driver-abc.so");
        std::fs::write(&driver, "x").unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o666)).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert!(scan.found.is_empty(), "{scan:?}");
        assert!(scan.skipped[0].contains("librustc_driver"), "{scan:?}");
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(rust_toolchains_in(home.path()).found.len(), 1);
        // A driver file that is a link is looked at where it points.
        let elsewhere = tempfile::tempdir().unwrap();
        let target = elsewhere.path().join("target.so");
        std::fs::write(&target, "x").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o666)).unwrap();
        std::fs::remove_file(&driver).unwrap();
        std::os::unix::fs::symlink(&target, lib.join("librustc_driver-link.so")).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert!(scan.found.is_empty(), "{scan:?}");
        std::fs::remove_file(lib.join("librustc_driver-link.so")).unwrap();
        // The libraries `rustc` loads besides its driver.
        let llvm = lib.join("libLLVM-21.so.1");
        std::fs::write(&llvm, "x").unwrap();
        std::fs::set_permissions(&llvm, std::fs::Permissions::from_mode(0o666)).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert!(scan.found.is_empty(), "{scan:?}");
        assert!(scan.skipped[0].contains("libLLVM"), "{scan:?}");
        std::fs::remove_file(&llvm).unwrap();
        // No `rustlib`: not a toolchain.
        std::fs::remove_dir(lib.join("rustlib")).unwrap();
        let scan = rust_toolchains_in(home.path());
        assert!(scan.found.is_empty(), "{scan:?}");
        assert!(scan.skipped[0].contains("rustlib"), "{scan:?}");
    }

    #[test]
    fn a_relative_or_empty_rustup_home_scans_nothing() {
        use std::ffi::OsString;
        let os = |t: &str| Some(OsString::from(t));
        assert_eq!(rustup_home_of(os("rustup"), os("/home/a")), None);
        assert_eq!(rustup_home_of(os(""), os("/home/a")), None);
        assert_eq!(rustup_home_of(None, os("home/a")), None);
        assert_eq!(rustup_home_of(None, os("")), None);
        assert_eq!(rustup_home_of(None, None), None);
        assert_eq!(
            rustup_home_of(os("/opt/rustup"), None),
            Some("/opt/rustup".into())
        );
        assert_eq!(
            rustup_home_of(None, os("/home/a")),
            Some("/home/a/.rustup".into())
        );
        // A relative path given to the scan itself reads nothing.
        assert_eq!(rust_toolchains_in(Path::new("rel")), RustScan::default());
    }

    #[test]
    fn a_toolchain_the_configuration_would_refuse_is_printed_as_a_comment() {
        let home = tempfile::tempdir().unwrap();
        fake_toolchain(home.path(), "1.97.0-x", "1.97.0");
        fake_toolchain(
            home.path(),
            "nightly-x86_64-unknown-linux-gnu",
            "1.99.0-nightly",
        );
        fake_toolchain(home.path(), "dev-x86_64-unknown-linux-gnu", "1.99.0-dev");
        let scan = rust_toolchains_in(home.path());
        let versions: Vec<&str> = scan.found.iter().map(|f| f.version.as_str()).collect();
        assert_eq!(versions, ["1.97.0"]);
        assert_eq!(scan.skipped.len(), 2, "{scan:?}");
        assert!(scan.skipped.iter().any(|l| l.contains("1.99.0-nightly")));
        assert!(scan.skipped.iter().any(|l| l.contains("1.99.0-dev")));
    }

    #[test]
    fn the_note_about_the_r_repository_is_only_comments() {
        assert!(R_REPOSITORY_NOTE.lines().all(|line| line.starts_with('#')));
        assert!(R_REPOSITORY_NOTE.contains("no default"));
        let parsed: toml::Table = R_REPOSITORY_NOTE.parse().unwrap();
        assert!(parsed.is_empty());
    }

    #[test]
    fn a_version_is_the_first_dotted_number() {
        assert_eq!(version_in("Python 3.13.1").as_deref(), Some("3.13.1"));
        assert_eq!(
            version_in("R version 4.5.1 (2025-06-13)").as_deref(),
            Some("4.5.1")
        );
        assert_eq!(version_in("no version here"), None);
    }
}
