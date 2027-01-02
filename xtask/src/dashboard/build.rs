//! The steps of a build, and the comparison of what it made with what is
//! committed.

use super::glue::keep_imports;
use super::glue_exports::take_exports;
use super::place::{Place, PlaceKind, command, read, succeed};
use super::tools::{self, Pins, sha256};
use super::wasm::sections;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const WASM: &str = "wasm32-unknown-unknown";

/// The built files beside `manifest.toml`.
const FILES: &[&str] = &["app.js", "app.wasm", "index.html", "theme-init.js"];

/// The record of a build.
const MANIFEST: &str = "manifest.toml";

/// What the files that no tool makes are copied from, in `dashboard/`.
const COPIES: &[(&str, &str)] = &[
    ("static/rust.html", "index.html"),
    ("static/theme-init.js", "theme-init.js"),
];

/// The end of `app.js`, in `dashboard/`.
const START: &str = "app/src/start.js";

/// The module, as the compiler writes it.
fn compiled(place: &Place) -> PathBuf {
    let release = place.target().join(WASM).join("release");
    release.join("dashboard_app.wasm")
}

/// Removes the module of an earlier build, so that a build which makes none
/// does not pass with the old one. For `all`, everything that was compiled.
pub fn forget_results(place: &Place, all: bool) -> Result<(), String> {
    let failed = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    let (target, module) = (place.target(), compiled(place));
    if all && target.exists() {
        std::fs::remove_dir_all(&target).map_err(|e| failed(&target, e))?;
    }
    std::fs::create_dir_all(&target).map_err(|e| failed(&target, e))?;
    match std::fs::remove_file(&module) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(&module, e)),
        _ => Ok(()),
    }
}

/// Builds the sources of the place without the network, and returns the
/// directory with the files.
pub fn build(place: &Place, pins: &Pins, platform: &str) -> Result<PathBuf, String> {
    let bin = tools::toolchain_bin(place, &pins.toolchain(platform))?;
    let release = tools::release(place, &bin.join("rustc"))?;
    if release != pins.channel {
        return Err(format!(
            "the toolchain is {release}, and {} is pinned",
            pins.channel
        ));
    }
    let bindgen = tools::program(place, &tools::archive(pins, "wasm-bindgen", platform)?)?;
    let optimizer = tools::program(place, &tools::archive(pins, "binaryen", platform)?)?;

    let steps = place.target().join("steps");
    let site = place.target().join("site");
    for dir in [&steps, &site] {
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::create_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }

    succeed(
        cargo(place, &bin)
            .env("CARGO_ENCODED_RUSTFLAGS", flags(place).join("\x1f"))
            .args(["build", "--release", "--package", "dashboard-app"])
            .args(["--target", WASM, "--locked", "--offline", "--manifest-path"])
            .arg(manifest_path(place)),
        "cargo build",
    )?;
    let compiled = compiled(place);
    if !compiled.is_file() {
        return Err(format!("the compiler made no {}", compiled.display()));
    }
    succeed(
        command(place, &bindgen.to_string_lossy())
            .args(["--target", "web", "--no-typescript", "--out-name", "app"])
            .arg("--out-dir")
            .arg(&steps)
            .arg(&compiled),
        "wasm-bindgen",
    )?;
    // Nothing but the glue and the module: a file beside them would be code
    // that a crate brought.
    let made = names(&steps)?;
    if made != BTreeSet::from(["app.js".to_owned(), "app_bg.wasm".to_owned()]) {
        return Err(format!("wasm-bindgen made {made:?}"));
    }
    succeed(
        command(place, &optimizer.to_string_lossy())
            .args(["-Oz", "--strip-debug", "--strip-producers"])
            .arg(steps.join("app_bg.wasm"))
            .arg("-o")
            .arg(site.join("app.wasm")),
        "wasm-opt",
    )?;

    let sources = place.sources().join("dashboard");
    let text = |path: PathBuf| {
        std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
    };
    let module = site.join("app.wasm");
    let module = std::fs::read(&module).map_err(|e| format!("{}: {e}", module.display()))?;
    let (imports, _) = sections(&module)?;
    let asked = imports.iter().map(|import| import.name.as_str()).collect();
    let glue = take_exports(&text(steps.join("app.js"))?)?;
    let mut glue = keep_imports(&glue, &asked)?;
    glue.push_str(&text(sources.join(START))?);
    write(&site.join("app.js"), glue.as_bytes())?;
    for (from, name) in COPIES {
        write(&site.join(name), text(sources.join(from))?.as_bytes())?;
    }
    let manifest = manifest(&site, place.kind, pins, &crates(place, &bin)?)?;
    write(&site.join(MANIFEST), manifest.as_bytes())?;
    Ok(site)
}

fn manifest_path(place: &Place) -> PathBuf {
    place.sources().join("dashboard/Cargo.toml")
}

fn cargo(place: &Place, bin: &Path) -> std::process::Command {
    let mut cargo = command(place, &bin.join("cargo").to_string_lossy());
    cargo.env("RUSTC", bin.join("rustc"));
    cargo
}

/// What the compiler is told beside the profile. The paths of the place have
/// fixed names in the module; of two that fit, the last counts.
///
/// Not `--cfg erase_components`, which Leptos offers to make the module
/// smaller: its attributes of any kind bring `Reflect.set` and the setter of
/// `innerHTML` into the glue, and the check of the glue refuses both.
fn flags(place: &Place) -> Vec<String> {
    [
        (place.cargo_home(), "cargo"),
        (place.root.join("rustup"), "rustc"),
        (place.sources(), "src"),
        (place.target(), "target"),
    ]
    .iter()
    .map(|(path, name)| format!("--remap-path-prefix={}={name}", path.display()))
    .collect()
}

/// The crates whose code is in the module, as `name version`.
fn crates(place: &Place, bin: &Path) -> Result<BTreeSet<String>, String> {
    let text = read(
        cargo(place, bin)
            .args(["tree", "--package", "dashboard-app", "--target", WASM])
            .args(["--edges", "normal,no-proc-macro", "--prefix", "none"])
            .args(["--format", "{p}", "--locked", "--offline"])
            .arg("--manifest-path")
            .arg(manifest_path(place)),
        "cargo tree",
    )?;
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut words = line.split(' ');
            match (words.next(), words.next().and_then(|v| v.strip_prefix('v'))) {
                (Some(name), Some(version)) => Ok(format!("{name} {version}")),
                _ => Err(format!("cargo tree wrote `{line}`")),
            }
        })
        .collect()
}

fn manifest(
    site: &Path,
    kind: PlaceKind,
    pins: &Pins,
    crates: &BTreeSet<String>,
) -> Result<String, String> {
    let mut out = format!(
        "# Written by `cargo xtask dashboard`: the place and the tools of the build, the\n\
         # files it made, and the crates whose code is in the module.\n\
         place = \"{}\"\n\n\
         [tools]\n\
         rust = \"{}\"\n\
         wasm-bindgen = \"{}\"\n\
         binaryen = \"{}\"\n\n\
         [files]\n",
        word(kind),
        pins.channel,
        pins.wasm_bindgen,
        pins.binaryen
    );
    for name in FILES {
        let path = site.join(name);
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        out.push_str(&format!(
            "\"{name}\" = {{ bytes = {}, sha256 = \"{}\" }}\n",
            bytes.len(),
            sha256(&bytes)
        ));
    }
    out.push_str("\n[module]\ncrates = [\n");
    for name in crates {
        out.push_str(&format!("    \"{name}\",\n"));
    }
    out.push_str("]\n");
    Ok(out)
}

fn word(kind: PlaceKind) -> &'static str {
    match kind {
        PlaceKind::One => "one",
        PlaceKind::Elsewhere => "elsewhere",
    }
}

/// Whether `manifest.toml` of `dir` is of the one place and of these pins, and
/// says what the files beside it are.
pub fn check_manifest(dir: &Path, pins: &Pins) -> Vec<String> {
    let path = dir.join(MANIFEST);
    let read = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|text| text.parse::<toml::Table>().map_err(|e| e.to_string()));
    let table = match read {
        Ok(table) => table,
        Err(e) => return vec![format!("{MANIFEST}: {e}")],
    };
    let mut problems = Vec::new();
    let place = table.get("place").and_then(toml::Value::as_str);
    if place != Some(word(PlaceKind::One)) {
        problems.push(format!(
            "{MANIFEST}: the files were not built in the one place (`place` is {place:?}): run \
             `cargo xtask dashboard` without --here"
        ));
    }
    for (tool, version) in [
        ("rust", &pins.channel),
        ("wasm-bindgen", &pins.wasm_bindgen),
        ("binaryen", &pins.binaryen),
    ] {
        let was = table.get("tools").and_then(|t| t.get(tool));
        if was.and_then(toml::Value::as_str) != Some(version) {
            problems.push(format!("{MANIFEST}: not built with {tool} {version}"));
        }
    }
    let listed = table.get("files").and_then(toml::Value::as_table);
    let listed: BTreeSet<&str> = listed
        .into_iter()
        .flat_map(|t| t.keys().map(String::as_str))
        .collect();
    if listed != FILES.iter().copied().collect() {
        problems.push(format!("{MANIFEST}: lists the files {listed:?}"));
    }
    match names(dir) {
        Ok(there) => {
            let want = FILES.iter().chain([&MANIFEST]).map(|n| (*n).to_owned());
            if there != want.collect() {
                problems.push(format!("the directory has the files {there:?}"));
            }
        }
        Err(problem) => problems.push(problem),
    }
    for name in FILES {
        let Ok(bytes) = std::fs::read(dir.join(name)) else {
            problems.push(format!("{name} cannot be read"));
            continue;
        };
        let entry = table.get("files").and_then(|f| f.get(*name));
        let sum = entry.and_then(|e| e.get("sha256")).and_then(|s| s.as_str());
        let size = entry
            .and_then(|e| e.get("bytes"))
            .and_then(toml::Value::as_integer);
        if sum != Some(&sha256(&bytes)) || size != i64::try_from(bytes.len()).ok() {
            problems.push(format!("{name} is not the file that {MANIFEST} names"));
        }
    }
    problems
}

/// Whether the committed files that come from a source without a tool are that
/// source.
pub fn check_copies(repo: &Path) -> Vec<String> {
    let committed = repo.join(super::COMMITTED);
    let sources = repo.join("dashboard");
    let mut problems = Vec::new();
    let mut check = |from: &str, name: &str, whole: bool| {
        let same = match (
            std::fs::read(sources.join(from)),
            std::fs::read(committed.join(name)),
        ) {
            (Ok(a), Ok(b)) => a == b || (!whole && !a.is_empty() && b.ends_with(&a)),
            _ => false,
        };
        if !same {
            problems.push(format!(
                "{name} is not made from dashboard/{from}: run `cargo xtask dashboard`"
            ));
        }
    };
    for (from, name) in COPIES {
        check(from, name, true);
    }
    check(START, "app.js", false);
    problems
}

/// Every entry of a directory, whatever it is.
fn names(dir: &Path) -> Result<BTreeSet<String>, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    std::fs::read_dir(dir)
        .map_err(failed)?
        .map(|entry| Ok(entry.map_err(failed)?.file_name().to_string_lossy().into()))
        .collect()
}

/// Says each file of `committed` that is not as `built` has it.
pub fn compare(built: &Path, committed: &Path) -> Result<(), Vec<String>> {
    let want = names(built).map_err(|e| vec![e])?;
    if want.is_empty() {
        return Err(vec!["the build made no file".to_owned()]);
    }
    let have = if committed.exists() {
        names(committed).map_err(|e| vec![e])?
    } else {
        BTreeSet::new()
    };
    let mut problems = Vec::new();
    for name in want.union(&have) {
        if !have.contains(name) {
            problems.push(format!("{name} is missing"));
        } else if !want.contains(name) {
            problems.push(format!("{name} is not made by the build"));
        } else {
            let plain =
                std::fs::symlink_metadata(committed.join(name)).is_ok_and(|found| found.is_file());
            let same = match (
                std::fs::read(built.join(name)),
                std::fs::read(committed.join(name)),
            ) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if !plain || !same {
                problems.push(format!("{name} differs"));
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Puts the built files in `committed`, and nothing else. It writes through no
/// link.
pub fn publish(built: &Path, committed: &Path) -> Result<(), String> {
    let failed = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    if committed.is_symlink() {
        return Err(format!("{} is a link; remove it", committed.display()));
    }
    std::fs::create_dir_all(committed).map_err(|e| failed(committed, e))?;
    let want = names(built)?;
    for name in names(committed)?.difference(&want) {
        let path = committed.join(name);
        std::fs::remove_file(&path).map_err(|e| failed(&path, e))?;
    }
    for name in &want {
        let (from, to) = (built.join(name), committed.join(name));
        let bytes = std::fs::read(&from).map_err(|e| failed(&from, e))?;
        if to.is_symlink() {
            std::fs::remove_file(&to).map_err(|e| failed(&to, e))?;
        }
        write(&to, &bytes)?;
    }
    Ok(())
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}
