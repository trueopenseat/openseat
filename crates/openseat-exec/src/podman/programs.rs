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
//!
//! Only what is decided is kept ([`Failure`]): a toolchain that did not
//! answer in time says something of the host's load, not of the image.

use crate::env::toolchain::{self, LINKERS, Toolchain};
use crate::env::{Libc, elf};
use crate::podman::images::{
    Bounds, Ended, Failure, MAX_ANSWER_BYTES, clean_word, cut, is_image_id,
};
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
    /// The time to look for them ended, so that they are not known.
    #[serde(skip)]
    pub libraries_late: bool,
    /// Whether the loader of glibc is where a program of the architecture
    /// names it.
    pub loader: bool,
    /// Files of Cargo's configuration that a build would read.
    pub cargo_config: Vec<PathBuf>,
    /// Whether it has certificates to trust a package host by.
    pub certificates: bool,
}

/// A toolchain that was listed, and what it is or why it cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundToolchain {
    pub listed: Interpreter,
    pub found: Result<Toolchain, Failure>,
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
    /// Whether everything here is a fact of the image, to be kept.
    pub fn is_decided(&self) -> bool {
        !self.libraries_late
            && !self
                .toolchains
                .iter()
                .any(|t| t.found.as_ref().is_err_and(|failure| failure.undecided))
    }

    /// The toolchains a build can use.
    pub fn usable(&self) -> Vec<Toolchain> {
        if self.linker.is_none() || !self.cargo_config.is_empty() {
            return Vec::new();
        }
        self.toolchains
            .iter()
            .filter_map(|toolchain| toolchain.found.clone().ok())
            .collect()
    }

    /// Whether it was found as this release looks, on this host.
    pub fn is_current(&self) -> bool {
        let listed: Vec<Interpreter> = self.toolchains.iter().map(|t| t.listed.clone()).collect();
        self.inputs == inputs(&listed, std::env::consts::ARCH)
    }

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
        if !self.cargo_config.is_empty() {
            let files: Vec<String> = self
                .cargo_config
                .iter()
                .map(|file| format!("`{}`", file.display()))
                .collect();
            offer.problems.push(format!(
                "the image has a configuration of Cargo at {}, which would change every Rust \
                 build. Remove it from the image",
                files.join(", ")
            ));
        }
        offer.usable = self
            .usable()
            .into_iter()
            .map(|toolchain| Interpreter {
                version: toolchain.listed,
                path: toolchain.cargo,
            })
            .collect();
        for toolchain in &self.toolchains {
            if let Err(failure) = &toolchain.found {
                offer.problems.push(format!(
                    "the Rust toolchain `{}` cannot be used{}: {}",
                    toolchain.listed.version,
                    if failure.undecided { " now" } else { "" },
                    failure.why
                ));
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
    if let Some(loader) = elf::glibc_loader(arch) {
        add("--loader", loader.to_owned());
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
    Bounds {
        wait: Duration::from_secs(
            programs(toolchains)
                .saturating_mul(super::images::VERSION_SECONDS)
                .saturating_add(60),
        ),
        answer_bytes: line_bytes(toolchains).saturating_add(MAX_LIBC),
    }
}

fn programs(toolchains: usize) -> u64 {
    u64::try_from(toolchains)
        .unwrap_or(u64::MAX)
        .saturating_mul(2)
}

/// The most the line of an answer can be: for each program 64 KiB of output,
/// each byte escaped as at most six, the names of the libraries, and some
/// more.
fn line_bytes(toolchains: usize) -> u64 {
    let names = (MAX_LIBRARIES * (MAX_NAME + 3)) as u64;
    programs(toolchains)
        .saturating_mul(6 * 64 * 1024 + 1024)
        .saturating_add(names + MAX_ANSWER_BYTES)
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
    libraries_late: bool,
    loaders: Vec<String>,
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
    #[serde(default)]
    undecided: bool,
}

#[derive(Deserialize)]
struct AnsweredLibc {
    size: u64,
}

const NOT_THE_SHIMS: &str = "its self-test for programs gave an answer that is not the shim's: \
     something in the image wrote it";

const CUT_SHORT: &str = "the answer of its self-test for programs is cut short: the disk of the \
     backend's data directory may be full, or a program of the image wrote into the answer";

/// Why a self-test that did not end well has no answer. The shim is the
/// host's, mounted into the image.
fn no_answer(status: i32) -> String {
    match status {
        2 => "the shim installed on this host does not know the self-test for programs, so it is \
              not of the Hub's release. Install the package of this release again"
            .to_owned(),
        1 => "the shim could not write the answer of its self-test for programs: the disk of the \
              backend's data directory may be full, or a program of the image wrote too much into \
              the answer"
            .to_owned(),
        137 => "its self-test for programs was killed before it answered, perhaps because it \
                needed more than its 256 MiB of memory"
            .to_owned(),
        129..=192 => format!(
            "its self-test for programs was ended by the signal {} before it answered",
            status - 128
        ),
        _ => format!(
            "the shim of this host ended the self-test for programs with the status {status} and \
             without an answer. Install the package of this release again if it goes on"
        ),
    }
}

/// The line of the answer of a self-test with `toolchains`, and what follows
/// it. An error: there is no answer, or none of the shim's.
fn read_answer(ended: &Ended, toolchains: usize) -> Result<(Answer, &[u8]), String> {
    if ended.status != 0 {
        return Err(no_answer(ended.status));
    }
    let answer = &ended.answer;
    // Looked for no further than the line can be long, so that what is read
    // as JSON is bounded too.
    let most = usize::try_from(line_bytes(toolchains)).unwrap_or(usize::MAX);
    let Some(end) = answer.iter().take(most).position(|b| *b == b'\n') else {
        let why = if answer.len() < most {
            CUT_SHORT
        } else {
            NOT_THE_SHIMS
        };
        return Err(why.to_owned());
    };
    let (line, rest) = (&answer[..end], &answer[end + 1..]);
    let said: Answer = serde_json::from_slice(line).map_err(|_| NOT_THE_SHIMS.to_owned())?;
    let size = said.libc.as_ref().map_or(0, |libc| libc.size);
    let follows = u64::try_from(rest.len()).unwrap_or(u64::MAX);
    if size > MAX_LIBC || follows > size || said.libraries.len() > MAX_LIBRARIES {
        return Err(NOT_THE_SHIMS.to_owned());
    }
    if follows < size {
        return Err(CUT_SHORT.to_owned());
    }
    Ok((said, rest))
}

/// What a self-test that ended says of the image `id` with the toolchains
/// `rust`, for the architecture `arch`. An error: it gave no answer to what
/// was asked, and nothing is known.
pub fn judge_programs(
    ended: &Ended,
    id: &str,
    rust: &[Interpreter],
    arch: &str,
) -> Result<ImagePrograms, String> {
    let (said, rest) = read_answer(ended, rust.len())?;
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
        libraries_late: said.libraries_late,
        loader: elf::glibc_loader(arch).is_some_and(|path| named(&said.loaders, Path::new(path))),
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
) -> Result<Toolchain, Failure> {
    let found = of_answer(said, &listed.path)?;
    if !toolchain::is_listed_release(&listed.version, &found.release) {
        return Err(format!(
            "its rustc reports {}, which is not this version; correct `version` or `path` in \
             `[[images]] rust`, or the image",
            found.release
        )
        .into());
    }
    if !builds_for(&found.host, arch) {
        return Err(format!(
            "it builds for `{}`, and this host is `{arch}`; name a toolchain of the host's \
             architecture",
            found.host
        )
        .into());
    }
    Ok(Toolchain {
        listed: listed.version.clone(),
        ..found
    })
}

/// The toolchain at `cargo` as the answer describes it, each text of it
/// plain.
fn of_answer(said: &[Answered], cargo: &Path) -> Result<Toolchain, Failure> {
    let said = said
        .iter()
        .find(|t| Path::new(&t.cargo) == cargo)
        .ok_or_else(|| not_reported(cargo))?;
    if said.rustup {
        return Err(toolchain::proxy_refused(cargo).into());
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
        return Err(format!("`{} -vV` does not answer as a rustc does", rustc.display()).into());
    }
    Ok(found)
}

/// The shim reports all it is asked about.
fn not_reported(program: &Path) -> Failure {
    Failure::undecided(format!(
        "the self-test did not report `{}`",
        program.display()
    ))
}

/// What a program printed, when it ran and ended well.
fn output<'a>(said: Option<&'a Said>, program: &Path) -> Result<&'a str, Failure> {
    let shown = program.display();
    let said = said.ok_or_else(|| not_reported(program))?;
    let why = match (said.ran, said.status) {
        (true, Some(0)) => return Ok(said.output.as_deref().unwrap_or_default()),
        (true, Some(status)) => format!("`{shown}` ended with the status {status}"),
        (true, None) => {
            return Err(Failure::undecided(format!(
                "`{shown}` was ended by a signal, perhaps for want of memory"
            )));
        }
        (false, _) => format!(
            "`{shown}` does not run in the image ({})",
            cut(said.error.as_deref().unwrap_or("no reason given"), 200)
        ),
    };
    Err(Failure {
        why,
        undecided: said.undecided,
    })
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

/// Toolchains as `(version, path)`, and the paths that are rustup's.
pub type DetectedRust = (Vec<(String, String)>, Vec<String>);

/// The toolchains an answer to [`DETECT_CARGOS`] shows, one for each
/// version. An error: why there is no answer.
pub fn detected(ended: &Ended) -> Result<DetectedRust, String> {
    let (said, _) = read_answer(ended, DETECT_CARGOS.len())?;
    let (mut found, mut rustups) = (Vec::<(String, String)>::new(), Vec::new());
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
    Ok((found, rustups))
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

/// Writes the file whole, and to the disk. What is not decided is refused.
pub fn write_programs(dir: &Path, programs: &ImagePrograms) -> std::io::Result<()> {
    if !programs.is_decided() {
        return Err(std::io::Error::other("not all of it is decided"));
    }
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
