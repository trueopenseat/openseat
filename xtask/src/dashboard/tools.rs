//! The pinned toolchain, crates and tools: which ones, and how they are
//! fetched.

use super::place::{Place, command, network_command, read, succeed};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The platform whose bytes are committed. Another processor gives others.
pub const COMMITTED_ON: &str = "x86_64-linux";

const WASM: &str = "wasm32-unknown-unknown";

/// The parts of the toolchain. With another one, such as `rust-src`, the
/// compiler writes other paths into the module.
const COMPONENTS: &[&str] = &["cargo", "rust-std", "rustc"];

/// The platform of this machine, as `tools.toml` names it.
pub fn platform() -> Result<&'static str, String> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Ok("x86_64-linux"),
        ("aarch64", "linux") => Ok("aarch64-linux"),
        ("aarch64", "macos") => Ok("aarch64-macos"),
        (arch, os) => Err(format!("no tools are pinned for {arch} {os}")),
    }
}

/// The compiler's name for the platform.
fn host(platform: &str) -> &'static str {
    match platform {
        "aarch64-linux" => "aarch64-unknown-linux-gnu",
        "aarch64-macos" => "aarch64-apple-darwin",
        _ => "x86_64-unknown-linux-gnu",
    }
}

/// The versions that the repository pins, which agree with each other.
#[derive(Debug)]
pub struct Pins {
    pub channel: String,
    pub wasm_bindgen: String,
    pub binaryen: String,
    table: toml::Table,
}

impl Pins {
    /// The name of the toolchain on `platform`.
    pub fn toolchain(&self, platform: &str) -> String {
        format!("{}-{}", self.channel, host(platform))
    }
}

/// An archive of a tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Archive {
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
    /// What is taken out of it; the first is the program.
    pub members: Vec<String>,
}

fn table(repo: &Path, file: &str) -> Result<toml::Table, String> {
    std::fs::read_to_string(repo.join(file))
        .map_err(|e| format!("{file}: {e}"))?
        .parse()
        .map_err(|e| format!("{file}: {e}"))
}

pub fn pins(repo: &Path) -> Result<Pins, String> {
    agree(
        &table(repo, "rust-toolchain.toml")?,
        &table(repo, "dashboard/rust-toolchain.toml")?,
        &table(repo, "dashboard/Cargo.lock")?,
        table(repo, "dashboard/tools.toml")?,
    )
}

/// The pins, when the dashboard has the root's toolchain and the tool
/// `wasm-bindgen` is the crate's.
pub fn agree(
    root: &toml::Table,
    dashboard: &toml::Table,
    lock: &toml::Table,
    tools: toml::Table,
) -> Result<Pins, String> {
    let channel = |of: &toml::Table, file: &str| {
        of.get("toolchain")
            .and_then(|t| t.get("channel"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{file} names no channel"))
    };
    let ours = channel(dashboard, "dashboard/rust-toolchain.toml")?;
    let roots = channel(root, "rust-toolchain.toml")?;
    if ours != roots {
        return Err(format!(
            "dashboard/rust-toolchain.toml names {ours}, and rust-toolchain.toml {roots}"
        ));
    }
    let crates: Vec<&str> = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("name").and_then(toml::Value::as_str) == Some("wasm-bindgen"))
        .filter_map(|p| p.get("version").and_then(toml::Value::as_str))
        .collect();
    let version = |tool: &str| {
        tools
            .get(tool)
            .and_then(|t| t.get("version"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("dashboard/tools.toml has no version of {tool}"))
    };
    let (wasm_bindgen, binaryen) = (version("wasm-bindgen")?, version("binaryen")?);
    if crates != [wasm_bindgen.as_str()] {
        return Err(format!(
            "dashboard/Cargo.lock has wasm-bindgen {}, and dashboard/tools.toml {wasm_bindgen}",
            crates.join(" and ")
        ));
    }
    Ok(Pins {
        channel: ours,
        wasm_bindgen,
        binaryen,
        table: tools,
    })
}

/// The archive of `tool` for `platform`.
pub fn archive(pins: &Pins, tool: &str, platform: &str) -> Result<Archive, String> {
    let bad = |why: &str| format!("dashboard/tools.toml, {tool}.{platform}: {why}");
    let entry = pins
        .table
        .get(tool)
        .and_then(|t| t.get(platform))
        .ok_or_else(|| bad("there is no such entry"))?;
    let text = |key: &str| {
        entry
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad(&format!("`{key}` is missing")))
    };
    let (url, sha256) = (text("url")?, text("sha256")?);
    if !url.starts_with("https://") {
        return Err(bad("`url` must be https://"));
    }
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad("`sha256` is not 64 hex digits"));
    }
    let bytes = entry
        .get("bytes")
        .and_then(toml::Value::as_integer)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| bad("`bytes` is missing"))?;
    let members: Vec<String> = entry
        .get("members")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(str::to_owned))
        .collect();
    if members.is_empty() {
        return Err(bad("`members` is missing"));
    }
    Ok(Archive {
        url,
        sha256: sha256.to_lowercase(),
        bytes,
        members,
    })
}

/// Where the program of `archive` is when it has been fetched.
pub fn program(place: &Place, archive: &Archive) -> Result<PathBuf, String> {
    let path = place
        .tools()
        .join(&archive.sha256)
        .join(&archive.members[0]);
    if path.is_file() {
        Ok(path)
    } else {
        Err(missing(&path))
    }
}

fn missing(path: &Path) -> String {
    format!(
        "{} is not there: run `cargo xtask dashboard --fetch`",
        path.display()
    )
}

/// The `bin` directory of the toolchain, when it has the parts it must have and
/// no others.
pub fn toolchain_bin(place: &Place, name: &str) -> Result<PathBuf, String> {
    let root = place.toolchain(name);
    let list = root.join("lib/rustlib/components");
    let text = std::fs::read_to_string(&list).map_err(|_| missing(&list))?;
    check_components(&text, name).map_err(|why| {
        format!(
            "{}: {why}; remove {} and run `cargo xtask dashboard --fetch`",
            root.display(),
            place.root.join("rustup").display()
        )
    })?;
    Ok(root.join("bin"))
}

/// Checks the list of parts that the installer keeps, such as
/// `rustc-x86_64-unknown-linux-gnu`.
pub fn check_components(text: &str, toolchain: &str) -> Result<(), String> {
    let host = toolchain.split_once('-').map_or("", |(_, host)| host);
    let mut want: Vec<String> = COMPONENTS.iter().map(|c| format!("{c}-{host}")).collect();
    want.push(format!("rust-std-{WASM}"));
    want.sort();
    let mut got: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    got.sort_unstable();
    if got == want {
        Ok(())
    } else {
        Err(format!(
            "the toolchain has the parts {}, and not {}",
            got.join(", "),
            want.join(", ")
        ))
    }
}

/// Fetches what is missing. The installer of the toolchain checks each part
/// against the release's list, Cargo each crate against the lock, and
/// [`unpack`] each tool against `tools.toml`. No code of a crate runs.
pub fn fetch(place: &Place, pins: &Pins, platform: &str) -> Result<(), String> {
    let name = pins.toolchain(platform);
    if toolchain_bin(place, &name).is_err() {
        let rustup = on_path("rustup").ok_or(
            "rustup is not on the path; it installs the toolchain of the dashboard's build",
        )?;
        succeed(
            network_command(place, &rustup.to_string_lossy()).args([
                "toolchain",
                "install",
                &name,
                "--profile",
                "minimal",
                "--target",
                WASM,
                "--no-self-update",
            ]),
            "rustup",
        )?;
    }
    let bin = toolchain_bin(place, &name)?;
    for tool in ["wasm-bindgen", "binaryen"] {
        let archive = archive(pins, tool, platform)?;
        if program(place, &archive).is_ok() {
            continue;
        }
        let file = place.tools().join("archive.tar.gz");
        // `-q` first: no configuration file of a user is read.
        succeed(
            network_command(place, "curl")
                .args(["-q", "--fail", "--silent", "--show-error", "--location"])
                .args(["--proto", "=https", "--retry", "3", "--max-filesize"])
                .arg(archive.bytes.to_string())
                .arg("--output")
                .arg(&file)
                .arg(&archive.url),
            &format!("the download of {}", archive.url),
        )?;
        unpack(place, &file, &archive)?;
    }
    succeed(
        network_command(place, &bin.join("cargo").to_string_lossy())
            .env("RUSTC", bin.join("rustc"))
            .args(["fetch", "--locked", "--manifest-path"])
            .arg(place.sources().join("dashboard/Cargo.toml")),
        "cargo fetch",
    )
}

/// Takes the members of a tool out of its archive `file`, when that has the
/// pinned size and checksum; removes the archive.
pub fn unpack(place: &Place, file: &Path, archive: &Archive) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", file.display());
    let bytes = std::fs::read(file).map_err(failed)?;
    std::fs::remove_file(file).map_err(failed)?;
    let got = sha256(&bytes);
    if bytes.len() as u64 != archive.bytes || got != archive.sha256 {
        return Err(format!(
            "{} has {} bytes and the SHA-256 {got}, and dashboard/tools.toml says {} bytes and {}",
            archive.url,
            bytes.len(),
            archive.bytes,
            archive.sha256
        ));
    }
    let (new, dir) = (
        place.tools().join("new"),
        place.tools().join(&archive.sha256),
    );
    for old in [&new, &dir] {
        if old.exists() {
            std::fs::remove_dir_all(old).map_err(|e| format!("{}: {e}", old.display()))?;
        }
    }
    std::fs::create_dir(&new).map_err(|e| format!("{}: {e}", new.display()))?;
    // The checked bytes, not the file again.
    let checked = new.join("archive.tar.gz");
    std::fs::write(&checked, bytes).map_err(|e| format!("{}: {e}", checked.display()))?;
    succeed(
        command(place, "tar")
            .args(["--no-same-owner", "-xzf"])
            .arg(&checked)
            .arg("-C")
            .arg(&new)
            .args(&archive.members),
        "tar",
    )?;
    std::fs::remove_file(&checked).map_err(|e| format!("{}: {e}", checked.display()))?;
    std::fs::rename(&new, &dir).map_err(|e| format!("{}: {e}", dir.display()))
}

pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A program of the caller's path.
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_absolute() && path.is_file())
}

/// The release that a compiler says it is.
pub fn release(place: &Place, rustc: &Path) -> Result<String, String> {
    let text = read(
        command(place, &rustc.to_string_lossy()).arg("-vV"),
        "rustc -vV",
    )?;
    text.lines()
        .find_map(|line| line.strip_prefix("release: "))
        .map(str::to_owned)
        .ok_or_else(|| "rustc -vV names no release".to_owned())
}
