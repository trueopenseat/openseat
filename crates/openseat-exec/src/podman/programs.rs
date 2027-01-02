//! What an image of the `podman` kind has for programs: its Rust
//! toolchains, its C linker, its C library and its libraries (RS10).
//!
//! A container of the role `selftest`, without network, runs
//! `shim selftest --programs` ([`openseat_shim`]). The shim reports and
//! [`judge_programs`] judges: which glibc the image has is read from the
//! bytes of its `libc.so.6`, never from what a program inside says.
//!
//! What was found is kept in a file of its own beside the image's record,
//! `<data dir>/podman-images/<id>.programs.json`. The record itself does not
//! change: an older release reads it as before, no image is examined again
//! for its Python, and a toolchain that fails does not make the image
//! unusable. The file is made again when the list of toolchains, the
//! architecture or [`PROGRAMS_VERSION`] changed, or when it cannot be read.
//!
//! An image may be made to mislead. Every byte of its answer is taken as
//! such: the answer is bounded, what it names counts only where the Hub
//! asked for it, and no text of it is kept or shown that is not plain.

use crate::env::toolchain::{self, LINKERS, Toolchain};
use crate::env::{Libc, elf};
use crate::podman::images::{Bounds, MAX_ANSWER_BYTES, clean_word, cut, is_image_id};
use crate::podman::spec::DATA_ROOT;
use openseat_types::config::Interpreter;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The version of what is asked and of how the answer is judged: a change
/// examines every image that has a file again.
pub const PROGRAMS_VERSION: u32 = 1;

/// The largest C library taken, as the shim's.
const MAX_LIBC: u64 = 16 << 20;
/// The most names of libraries kept, as the shim's.
const MAX_LIBRARIES: usize = 8192;
/// The longest name of a library.
const MAX_NAME: usize = 255;
/// The most of what `rustc -vV` says that is kept. It is part of the key of
/// an environment.
const MAX_VERBOSE: usize = 4096;
/// The most of a file of [`ImagePrograms`] that is read: the names of the
/// libraries, and some more.
const MAX_FILE: u64 = 8 << 20;

/// Where a system keeps the certificates it trusts.
const CERTIFICATES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

/// What an image has for programs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePrograms {
    pub id: String,
    /// [`inputs`] of the examination.
    pub inputs: String,
    /// Each toolchain that was listed, in the order of the list.
    pub toolchains: Vec<FoundToolchain>,
    /// The first C linker a build finds.
    pub linker: Option<PathBuf>,
    /// The C library, when it is glibc and its version is known.
    pub libc: Option<Libc>,
    /// The 64-bit libraries of the architecture in the usual directories.
    pub libraries: BTreeSet<String>,
    /// The image has more libraries than are kept.
    pub libraries_cut: bool,
    /// Files of Cargo's configuration that a build would read.
    pub cargo_config: Vec<PathBuf>,
    /// Whether it has certificates to trust a package host by.
    pub certificates: bool,
}

/// A toolchain that was listed, and what it is or why it cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundToolchain {
    pub listed: Interpreter,
    pub found: Result<Toolchain, String>,
}

/// What of the list of toolchains can be used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offer {
    pub usable: Vec<Interpreter>,
    /// Why the others cannot.
    pub problems: Vec<String>,
    /// What else the operator should know.
    pub notes: Vec<String>,
}

impl ImagePrograms {
    pub fn offer(&self) -> Offer {
        let mut offer = Offer::default();
        if self.toolchains.is_empty() {
            return offer;
        }
        if self.linker.is_none() {
            offer.problems.push(format!(
                "the image has no C linker, which every Rust build needs: none of {} is there. \
                 Install the distribution's C compiler in the image",
                LINKERS.join(", ")
            ));
        }
        if let Some(file) = self.cargo_config.first() {
            offer.problems.push(format!(
                "the image has a configuration of Cargo at `{}`, which would change every Rust \
                 build. Remove it from the image",
                file.display()
            ));
        }
        let builds = offer.problems.is_empty();
        for toolchain in &self.toolchains {
            match &toolchain.found {
                Ok(_) if builds => offer.usable.push(toolchain.listed.clone()),
                Ok(_) => {}
                Err(why) => offer.problems.push(format!(
                    "the Rust toolchain `{}` cannot be used: {why}",
                    toolchain.listed.version
                )),
            }
        }
        if !self.certificates {
            offer.notes.push(
                "the image has no certificates to trust a package host by, so only a Rust \
                 project that brings its crates can be built in it. Install the distribution's \
                 `ca-certificates` in the image"
                    .to_owned(),
            );
        }
        offer
    }
}

/// What an examination depends on, beside the image's id.
pub fn inputs(rust: &[Interpreter], arch: &str) -> String {
    serde_json::json!({ "rust": rust, "arch": arch, "programs": PROGRAMS_VERSION }).to_string()
}

/// The files of Cargo's configuration above the place of a build, which
/// Cargo reads: those in a `.cargo` of each directory above the kind's data.
/// Below it a container sees only what the Hub mounts.
fn cargo_configs() -> Vec<PathBuf> {
    Path::new(DATA_ROOT)
        .ancestors()
        .skip(1)
        .flat_map(|above| ["config.toml", "config"].map(|name| above.join(".cargo").join(name)))
        .collect()
}

/// The arguments of the self-test that asks for the toolchains at `cargos`
/// and for the rest, its answer going to `out_in`.
pub fn args(out_in: &str, cargos: &[&Path], arch: &str) -> Vec<String> {
    let mut args: Vec<String> = ["selftest", "--out", out_in, "--programs"]
        .map(str::to_owned)
        .into();
    let mut add = |flag: &str, path: String| args.extend([flag.to_owned(), path]);
    for cargo in cargos {
        add("--toolchain", cargo.to_string_lossy().into_owned());
    }
    for dir in elf::library_dirs(arch) {
        add("--library-dir", dir);
    }
    for linker in LINKERS {
        add("--linker", linker.to_owned());
    }
    for file in cargo_configs() {
        add("--config", file.to_string_lossy().into_owned());
    }
    for file in CERTIFICATES {
        add("--certificates", file.to_owned());
    }
    args
}

/// The bounds of that container: each of the two programs of a toolchain may
/// take its whole time and print its whole output, the names of the
/// libraries all be there, and the C library be as large as can be.
pub fn bounds(toolchains: usize) -> Bounds {
    let programs = 2 * u64::try_from(toolchains).unwrap_or(u64::MAX / 2);
    let names = (MAX_LIBRARIES * (MAX_NAME + 3)) as u64;
    Bounds {
        wait: Duration::from_secs(
            programs
                .saturating_mul(super::images::VERSION_SECONDS)
                .saturating_add(60),
        ),
        // 64 KiB of output, each byte escaped as at most six.
        answer_bytes: programs
            .saturating_mul(6 * 64 * 1024 + 1024)
            .saturating_add(names + MAX_LIBC + MAX_ANSWER_BYTES),
    }
}

/// The line of the shim's answer. What the Hub does not know is left out.
#[derive(Deserialize)]
struct Answer {
    toolchains: Vec<Answered>,
    linkers: Vec<String>,
    configs: Vec<String>,
    certificates: Vec<String>,
    libraries: Vec<String>,
    libraries_cut: bool,
    libc: Option<AnsweredLibc>,
}

#[derive(Deserialize)]
struct Answered {
    cargo: String,
    rustup: bool,
    cargo_says: Option<Said>,
    rustc_says: Option<Said>,
}

#[derive(Deserialize)]
struct Said {
    ran: bool,
    status: Option<i32>,
    output: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct AnsweredLibc {
    size: u64,
}

/// What the answer `answer` says of the image `id` with the toolchains
/// `rust`, for the architecture `arch`. An error: it is no answer to what
/// was asked, and nothing is known.
pub fn judge_programs(
    answer: &[u8],
    id: &str,
    rust: &[Interpreter],
    arch: &str,
) -> Result<ImagePrograms, String> {
    let end = answer.iter().position(|b| *b == b'\n').ok_or(
        "its self-test for programs gave no answer: the shim in the image is not the Hub's of \
         this release, or something in the image ended it",
    )?;
    let (line, rest) = (&answer[..end], &answer[end + 1..]);
    let broken = || {
        "its self-test for programs gave an answer that is not the shim's: something in the \
         image wrote it"
            .to_owned()
    };
    let said: Answer = serde_json::from_slice(line).map_err(|_| broken())?;
    let size = said.libc.as_ref().map_or(0, |libc| libc.size);
    if u64::try_from(rest.len()) != Ok(size)
        || size > MAX_LIBC
        || said.libraries.len() > MAX_LIBRARIES
    {
        return Err(broken());
    }
    let libraries: BTreeSet<String> = said
        .libraries
        .iter()
        .filter(|name| {
            (1..=MAX_NAME).contains(&name.len())
                && name.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
        })
        .cloned()
        .collect();
    // A buffer of its own: the library follows a line of any length, and the
    // reader takes only bytes that begin at an aligned place in memory.
    let library = rest.to_vec();
    let libc = said
        .libc
        .as_ref()
        .filter(|_| elf::read_arch(&library) == Some(arch))
        .and_then(|_| elf::glibc_defined(&library))
        .map(|version| Libc {
            name: "glibc".to_owned(),
            version: version.to_string(),
        });
    // Of the places asked for, those the answer names.
    let named = |list: &[String], path: &Path| list.iter().any(|l| Path::new(l) == path);
    Ok(ImagePrograms {
        id: id.to_owned(),
        inputs: inputs(rust, arch),
        toolchains: rust
            .iter()
            .map(|listed| FoundToolchain {
                listed: listed.clone(),
                found: judge_toolchain(&said.toolchains, listed, arch),
            })
            .collect(),
        linker: LINKERS
            .iter()
            .map(PathBuf::from)
            .find(|path| named(&said.linkers, path)),
        libc,
        libraries,
        libraries_cut: said.libraries_cut,
        cargo_config: cargo_configs()
            .into_iter()
            .filter(|path| named(&said.configs, path))
            .collect(),
        certificates: CERTIFICATES
            .iter()
            .any(|path| named(&said.certificates, Path::new(path))),
    })
}

/// What one listed toolchain is, or why it cannot be used.
fn judge_toolchain(
    said: &[Answered],
    listed: &Interpreter,
    arch: &str,
) -> Result<Toolchain, String> {
    let found = of_answer(said, &listed.path)?;
    if !toolchain::is_listed_release(&listed.version, &found.release) {
        return Err(format!(
            "its rustc reports {}, which is not this version; correct `version` or `path` in \
             `[[images]] rust`, or the image",
            found.release
        ));
    }
    if !builds_for(&found.host, arch) {
        return Err(format!(
            "it builds for `{}`, and this host is `{arch}`; name a toolchain of the host's \
             architecture",
            found.host
        ));
    }
    Ok(Toolchain {
        listed: listed.version.clone(),
        ..found
    })
}

/// The toolchain at `cargo` as the answer describes it, each text of it
/// plain.
fn of_answer(said: &[Answered], cargo: &Path) -> Result<Toolchain, String> {
    let shown = cargo.display();
    let said = said
        .iter()
        .find(|t| Path::new(&t.cargo) == cargo)
        .ok_or_else(|| format!("the self-test did not report `{shown}`"))?;
    if said.rustup {
        return Err(toolchain::proxy_refused(cargo));
    }
    let rustc = cargo.with_file_name("rustc");
    let cargo_says = output(said.cargo_says.as_ref(), cargo)?;
    let verbose = output(said.rustc_says.as_ref(), &rustc)?;
    let plain = verbose.len() <= MAX_VERBOSE
        && verbose
            .bytes()
            .all(|b| b == b'\n' || b == b' ' || b.is_ascii_graphic());
    let found = toolchain::toolchain_of(cargo, cargo_says, verbose)?;
    let words = [&found.release, &found.host];
    if !plain
        || words.iter().any(|word| clean_word(word) != **word)
        || !(found.commit.is_empty() || clean_word(&found.commit) == found.commit)
    {
        return Err(format!(
            "`{} -vV` does not answer as a rustc does",
            rustc.display()
        ));
    }
    Ok(found)
}

/// What a program printed, when it ran and ended well.
fn output<'a>(said: Option<&'a Said>, program: &Path) -> Result<&'a str, String> {
    let shown = program.display();
    let said = said.ok_or_else(|| format!("the self-test did not report `{shown}`"))?;
    if !said.ran {
        return Err(format!(
            "`{shown}` does not run in the image ({})",
            cut(said.error.as_deref().unwrap_or("no reason given"), 200)
        ));
    }
    match said.status {
        Some(0) => Ok(said.output.as_deref().unwrap_or_default()),
        Some(status) => Err(format!("`{shown}` ended with the status {status}")),
        None => Err(format!("`{shown}` was ended by a signal")),
    }
}

/// Whether a rustc whose `host:` is `host` builds for Linux on `arch`.
fn builds_for(host: &str, arch: &str) -> bool {
    let mut parts = host.split('-');
    let machine = match parts.next().unwrap_or_default() {
        "powerpc64le" => "powerpc64",
        "riscv64gc" | "riscv64a23" => "riscv64",
        other => other,
    };
    machine == arch && parts.any(|part| part == "linux")
}

/// Where `detect-interpreters --image` looks for a toolchain. Those of the
/// official Rust images are below `/usr/local/rustup/toolchains`, each in a
/// directory of its own name, and what is in the usual directories there is
/// rustup's.
pub const DETECT_CARGOS: [&str; 4] = [
    "/opt/rust/bin/cargo",
    "/usr/local/bin/cargo",
    "/usr/bin/cargo",
    "/usr/local/cargo/bin/cargo",
];

/// The toolchains an answer to [`DETECT_CARGOS`] shows, as `(version, path)`,
/// one for each version, and the paths that are rustup's.
pub fn detected(answer: &[u8]) -> (Vec<(String, String)>, Vec<String>) {
    let line = answer.split(|b| *b == b'\n').next().unwrap_or_default();
    let (mut found, mut rustups) = (Vec::<(String, String)>::new(), Vec::new());
    let Ok(said) = serde_json::from_slice::<Answer>(line) else {
        return (found, rustups);
    };
    for cargo in DETECT_CARGOS {
        if said.toolchains.iter().any(|t| t.cargo == cargo && t.rustup) {
            rustups.push(cargo.to_owned());
        } else if let Ok(toolchain) = of_answer(&said.toolchains, Path::new(cargo))
            && !found
                .iter()
                .any(|(version, _)| *version == toolchain.release)
        {
            found.push((toolchain.release, cargo.to_owned()));
        }
    }
    (found, rustups)
}

fn path_of(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.programs.json"))
}

/// What is kept of the image `id`: `None` when it was not examined, and an
/// error when the file is there and cannot be read or is another image's.
pub fn read_programs(dir: &Path, id: &str) -> Result<Option<ImagePrograms>, String> {
    if !is_image_id(id) {
        return Err(format!("`{}` is not an image id", cut(id, 80)));
    }
    let failed = |e: &dyn std::fmt::Display| {
        format!("what was found in the image {id} for programs cannot be read: {e}")
    };
    let mut text = Vec::new();
    match std::fs::File::open(path_of(dir, id)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(&e)),
        Ok(file) => file
            .take(MAX_FILE)
            .read_to_end(&mut text)
            .map_err(|e| failed(&e))?,
    };
    let programs: ImagePrograms = serde_json::from_slice(&text).map_err(|e| failed(&e))?;
    if programs.id != id {
        return Err(failed(&"it names another image"));
    }
    Ok(Some(programs))
}

/// Writes the file whole, and to the disk.
pub fn write_programs(dir: &Path, programs: &ImagePrograms) -> std::io::Result<()> {
    if !is_image_id(&programs.id) {
        return Err(std::io::Error::other("not an image id"));
    }
    std::fs::create_dir_all(dir)?;
    crate::podman::kind::build::write_whole(
        &path_of(dir, &programs.id),
        &serde_json::to_vec(programs).map_err(std::io::Error::other)?,
    )
}

#[cfg(test)]
mod tests;
