//! An uploaded program (RS6): the checks of the file, and its copy into an
//! environment.
//!
//! `prebuilt_binary` brings one finished program in the bundle. The Hub
//! reads its headers when a deployment is planned ([`check_binary`]), and
//! later copies it to `{env}/bin/<name>` itself: no build, no unit and no
//! request to the helper. It never runs the file.
//!
//! What runs is what was checked: the copy is hashed as it is written, and
//! then checked itself, where nobody but the Hub can change it. A file that
//! differs from what the plan says is refused, whenever it was changed.

use super::elf::{self, ElfFacts, ElfRefusal, GlibcVersion, Linking};
use super::rust_cargo::{only_the_program, put_program};
use super::two_phase::mib;
use super::{
    CacheScope, EnvBuilder, EnvRecord, KeyInput, Lease, Libc, PROCEDURE_VERSION, RustKey,
    environment_key, finish, hex, now_millis, off_runtime, remove_tree, uploaded_program_refused,
};
use crate::backend::{BoxFuture, EnvKind, EnvironmentSpec, Interpreter, LogSink, io_error};
use crate::logs;
use crate::podman::programs::ImagePrograms;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BuildId, SpaceId};
use openseat_types::plan::{CheckedBinary, EnvironmentPlan, uploaded_path_refused};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

/// The version of the checks and the copy, in the key where other kinds
/// have the version of their tool.
const TOOL_VERSION: &str = "prebuilt 1";
/// The most libraries a message names, and the most characters it shows of
/// a text that comes from the file.
const SHOWN_LIBRARIES: usize = 10;
const SHOWN_TEXT: usize = 100;

/// Where the loader and the libraries of an instance are.
#[derive(Clone, Copy, Debug)]
pub enum Libraries<'a> {
    /// Below the directory that is its `/`.
    Root(&'a Path),
    /// In an image, which was examined.
    Image(&'a ImagePrograms),
}

impl Libraries<'_> {
    /// What the messages call the place.
    fn place(self) -> &'static str {
        match self {
            Libraries::Root(_) => "this server",
            Libraries::Image(_) => "the image",
        }
    }

    /// Whether the loader `path` is there: that of glibc for the architecture.
    fn has_loader(self, path: &str) -> bool {
        match self {
            Libraries::Root(root) => elf::sandbox_has(root, path),
            Libraries::Image(programs) => programs.loader,
        }
    }

    fn has(self, arch: &str, name: &str) -> bool {
        match self {
            Libraries::Root(root) => elf::sandbox_has_library(root, arch, name),
            Libraries::Image(programs) => programs.libraries.contains(name),
        }
    }

    /// Whether there are more than are known.
    fn cut(self) -> bool {
        matches!(self, Libraries::Image(programs) if programs.libraries_cut)
    }
}

/// What an instance finds around its program.
#[derive(Clone, Copy, Debug)]
pub struct Sandbox<'a> {
    pub libraries: Libraries<'a>,
    pub arch: &'a str,
    pub libc: Option<&'a Libc>,
}

/// What `prepare` copies for a `prebuilt_binary` environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrebuiltSpec {
    /// The file, relative to the bundle's root.
    pub path: String,
    /// The program's name in the environment: the last part of `path`.
    pub name: String,
    /// What the Hub found when the deployment was planned.
    pub checked: CheckedBinary,
}

/// The name of the program at `path`, which must be a path
/// [`uploaded_path_refused`] accepts.
fn program_name(path: &str) -> Result<&str> {
    let refused = |why: &str| {
        Error::new(
            ErrorCode::PlanInvalidProjectFile,
            format!(
                "the program's path `{}` {why}; name a file relative to the bundle's root, such \
                 as `dist/hello`",
                shown(path)
            ),
        )
    };
    if let Some(why) = uploaded_path_refused(path) {
        return Err(refused(why));
    }
    Ok(path.rsplit('/').next().unwrap_or(path))
}

/// A text from a file or a definition, safe to show: escaped and cut.
fn shown(text: &str) -> String {
    let mut short: String = text.escape_debug().take(SHOWN_TEXT).collect();
    if text.escape_debug().nth(SHOWN_TEXT).is_some() {
        short.push_str("...");
    }
    short
}

fn not_a_program(path: &str, refusal: &ElfRefusal) -> Error {
    if let ElfRefusal::TooLarge { size, max } = refusal {
        return Error::new(
            ErrorCode::BinaryTooLarge,
            format!(
                "`{}` is {size} bytes, and `rust.binary_max_size` allows {max}. Build it for \
                 release and strip it (`strip = true` in `[profile.release]`), or ask the \
                 operator to raise the limit",
                shown(path)
            ),
        );
    }
    Error::new(
        ErrorCode::BinaryNotElf,
        format!(
            "`{}` is not a program this server can run. {}",
            shown(path),
            refusal.says()
        ),
    )
}

/// The bundle no longer holds the file that was planned.
fn changed() -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        "the bundle changed after it was planned; deploy again",
    )
}

/// Opens the regular file `path` of the bundle. Each part is opened from the
/// directory before it and no link is followed, so nothing outside the
/// bundle is ever opened, and what is judged is the file that was opened.
fn open_in_bundle(bundle: &Path, path: &str) -> Result<File> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
    let failed = |e: Errno| match e {
        Errno::NOENT => Error::new(
            ErrorCode::PlanInvalidProjectFile,
            format!(
                "the bundle holds no file `{}`; a directory such as `target/` may be left out of \
                 an upload, so put the program into another one",
                shown(path)
            ),
        ),
        // A part that is longer than a name can be, 255 bytes on Linux.
        Errno::NAMETOOLONG => Error::new(
            ErrorCode::PlanInvalidProjectFile,
            format!(
                "the program's path `{}` has a part that is too long for a file's name",
                shown(path)
            ),
        ),
        // A link where a directory must be is `ENOTDIR`.
        Errno::LOOP | Errno::NOTDIR | Errno::NXIO => not_a_program(path, &ElfRefusal::NotRegular),
        Errno::ACCESS => not_a_program(path, &ElfRefusal::Unreadable("permission denied".into())),
        e => io_error("cannot read the uploaded program", &e.into()),
    };
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    // The bundle's own place is the Hub's, and may be behind a link.
    let mut dir = rustix::fs::open(bundle, directory, Mode::empty())
        .map_err(|e| io_error("cannot open the bundle", &e.into()))?;
    let (directories, name) = path.rsplit_once('/').unwrap_or(("", path));
    for part in directories.split('/').filter(|part| !part.is_empty()) {
        dir = openat(&dir, part, directory | OFlags::NOFOLLOW, Mode::empty()).map_err(failed)?;
    }
    // Looked at first: to open a pipe or a device may already do something.
    let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(failed)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(not_a_program(path, &ElfRefusal::NotRegular));
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file =
        File::from(openat(&dir, name, flags | OFlags::CLOEXEC, Mode::empty()).map_err(failed)?);
    let regular = file
        .metadata()
        .map_err(|e| io_error("cannot read the uploaded program", &e))?
        .is_file();
    if !regular {
        return Err(not_a_program(path, &ElfRefusal::NotRegular));
    }
    Ok(file)
}

/// A reader that hashes and counts what it hands out.
struct Hashing<R> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
}

impl<R: Read> Hashing<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

/// The program's headers against the sandbox (§10): the architecture, the
/// loader, the glibc version and the libraries.
fn judge(path: &str, facts: &ElfFacts, sandbox: &Sandbox<'_>) -> Result<()> {
    let program = shown(path);
    let place = sandbox.libraries.place();
    if facts.arch != Some(sandbox.arch) {
        return Err(Error::new(
            ErrorCode::BinaryWrongArchitecture,
            format!(
                "`{program}` was built for {}, and {place} is {}. Build it for {1}",
                facts
                    .arch
                    .map_or_else(|| format!("machine {}", facts.machine), str::to_owned),
                sandbox.arch
            ),
        ));
    }
    let Linking::Dynamic { interpreter } = &facts.linking else {
        return Ok(());
    };
    let static_build = format!(
        "Build it for glibc, or as a static program, for example with `cargo build --release \
         --target {}-unknown-linux-musl`",
        sandbox.arch
    );
    let unsupported = |why: String| {
        Error::new(
            ErrorCode::BinaryLibcUnsupported,
            format!("{why}. {static_build}"),
        )
    };
    if elf::glibc_loader(sandbox.arch) != Some(interpreter.as_str()) {
        return Err(unsupported(format!(
            "`{program}` is started by the loader `{}`, and {place} runs only programs that \
             use the loader of glibc",
            shown(interpreter)
        )));
    }
    let glibc = sandbox
        .libc
        .filter(|libc| libc.name == "glibc")
        .and_then(|libc| GlibcVersion::parse(&libc.version))
        .filter(|_| sandbox.libraries.has_loader(interpreter));
    let Some(glibc) = glibc else {
        return Err(unsupported(format!(
            "`{program}` needs glibc, which {place} does not have"
        )));
    };
    if let Some(need) = &facts.glibc_unknown {
        return Err(unsupported(format!(
            "`{program}` needs `{}` of glibc, which is no version that this server can check for",
            shown(need)
        )));
    }
    if let Some(needs) = facts.glibc_needed.filter(|needs| *needs > glibc) {
        return Err(Error::new(
            ErrorCode::BinaryGlibcTooNew,
            format!(
                "`{program}` needs glibc {needs}, and {place} has {glibc}. Build it on a \
                 system that is not newer, or as a static program, for example \
                 for `{}-unknown-linux-musl`",
                sandbox.arch
            ),
        ));
    }
    let missing: Vec<&String> = facts
        .needed
        .iter()
        .filter(|name| !sandbox.libraries.has(sandbox.arch, name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut names = missing
        .iter()
        .take(SHOWN_LIBRARIES)
        .map(|name| format!("`{}`", shown(name)))
        .collect::<Vec<_>>()
        .join(", ");
    if missing.len() > SHOWN_LIBRARIES {
        names.push_str(&format!(" and {} more", missing.len() - SHOWN_LIBRARIES));
    }
    let known = if sandbox.libraries.cut() {
        ", as far as is known: it has more libraries than the Hub reads"
    } else {
        ""
    };
    Err(Error::new(
        ErrorCode::BinaryLibraryMissing,
        format!(
            "`{program}` needs libraries that {place} does not have{known}: {names}. A library \
             in the bundle beside the program is not found. Link them into the program, or ask \
             the operator to install them"
        ),
    ))
}

fn found(facts: &ElfFacts, sha256: String) -> CheckedBinary {
    CheckedBinary {
        sha256,
        size: facts.size,
        arch: facts.arch.unwrap_or("unknown").to_owned(),
        linking: match facts.linking {
            Linking::Static => "static",
            Linking::StaticPie => "static-pie",
            Linking::Dynamic { .. } => "dynamic",
        }
        .to_owned(),
        glibc: facts.glibc_needed.map(|version| version.to_string()),
    }
}

/// Checks the program `path` of the unpacked `bundle`, at most `max` bytes,
/// against `sandbox`.
///
/// Opens the file once, below the bundle's root and without following a
/// link; reads headers and the SHA-256 from that handle. Never runs it.
///
/// Fails with `plan.invalid_project_file` for a path that is not a plain one
/// or not there, `binary.too_large`, `binary.not_elf`,
/// `binary.wrong_architecture`, `binary.libc_unsupported`,
/// `binary.glibc_too_new` or `binary.library_missing`.
pub fn check_binary(
    bundle: &Path,
    path: &str,
    max: u64,
    sandbox: &Sandbox<'_>,
) -> Result<CheckedBinary> {
    program_name(path)?;
    let mut file = open_in_bundle(bundle, path)?;
    let facts = elf::read_open(&file, max).map_err(|refusal| not_a_program(path, &refusal))?;
    judge(path, &facts, sandbox)?;
    let failed = |e| io_error("cannot read the uploaded program", &e);
    file.rewind().map_err(failed)?;
    // One byte more than there was: a file that grows is not read on.
    let mut hashing = Hashing::new(file.take(facts.size.min(max).saturating_add(1)));
    std::io::copy(&mut hashing, &mut std::io::sink()).map_err(failed)?;
    if hashing.bytes != facts.size {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            "the program changed while it was checked; deploy again",
        ));
    }
    Ok(found(&facts, hex(&hashing.hasher.finalize())))
}

impl EnvBuilder {
    /// What an instance of this backend finds: the host's own system.
    fn sandbox(&self) -> Sandbox<'_> {
        Sandbox {
            libraries: Libraries::Root(Path::new("/")),
            arch: &self.platform.arch,
            libc: self.platform.libc.as_ref(),
        }
    }

    /// [`check_binary`] against the sandbox of this backend's instances.
    pub fn check_binary(&self, bundle: &Path, path: &str, max: u64) -> Result<CheckedBinary> {
        check_binary(bundle, path, max, &self.sandbox())
    }

    /// Plans a `prebuilt_binary` environment from what was found in the
    /// file, which is not opened here. The environment is private to the
    /// space. A plan whose file was not checked is refused.
    pub(super) fn plan_prebuilt(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
        image: Option<&str>,
    ) -> Result<EnvironmentSpec> {
        let EnvironmentPlan::PrebuiltBinary { path, checked } = plan else {
            return Err(Error::new(
                ErrorCode::PlanScriptError,
                "not the plan of an uploaded program",
            ));
        };
        let Some(checked) = checked else {
            return Err(uploaded_program_refused());
        };
        let name = program_name(path)?;
        let libc = self.platform.libc.as_ref().map_or_else(
            || "none".to_owned(),
            |l| format!("{} {}", l.name, l.version),
        );
        let key = environment_key(&KeyInput {
            kind: EnvKind::PrebuiltBinary,
            procedure_version: PROCEDURE_VERSION,
            lockfile_sha256: &checked.sha256,
            interpreter_version: "",
            interpreter_path: "",
            platform: &self.platform,
            backend: &self.settings.backend,
            cache: &CacheScope::none(),
            repositories: &[],
            tool_version: TOOL_VERSION,
            private_space_id: Some(space_id),
            image,
            rust: Some(RustKey {
                libc: &libc,
                source: "",
                selection: name,
                vendor: "",
                registries: &[],
            }),
            elixir: None,
        });
        Ok(EnvironmentSpec {
            key,
            kind: EnvKind::PrebuiltBinary,
            // There is none, and nothing reads one.
            lockfile: PathBuf::new(),
            interpreter: Interpreter {
                version: String::new(),
                path: PathBuf::new(),
            },
            build_id: BuildId::new(),
            space_id,
            private_space_id: Some(space_id),
            steps: Vec::new(),
            bundle: Some(bundle_dir.to_path_buf()),
            image: image.map(str::to_owned),
            before_replacing: None,
            taking_up: None,
            rust: None,
            prebuilt: Some(PrebuiltSpec {
                path: path.clone(),
                name: name.to_owned(),
                checked: checked.clone(),
            }),
            elixir: None,
        })
    }
}

/// What a runner discards of a copy that was cut off: nothing, as the copy
/// is the Hub's own and no unit or helper knows of it.
///
/// It is not ready at once. A copy may still be writing on its own thread
/// when the call that wanted it is dropped, so what it left is not removed
/// from the drop, but from a task that takes the key's lock, which that
/// thread holds to its end.
pub(super) fn nothing_to_discard() -> BoxFuture<'static, Result<()>> {
    Box::pin(async {
        tokio::task::yield_now().await;
        Ok(())
    })
}

/// Copies the file to `{env}/bin/<name>` and hashes what it copies; then
/// checks the copy as the file was checked. Blocking.
fn copy(
    bundle: &Path,
    prebuilt: &PrebuiltSpec,
    env_dir: &Path,
    sandbox: &Sandbox<'_>,
) -> Result<()> {
    let checked = &prebuilt.checked;
    let file = open_in_bundle(bundle, &prebuilt.path).map_err(|e| match e.code {
        // It was there, and a plain file.
        ErrorCode::PlanInvalidProjectFile | ErrorCode::BinaryNotElf => changed(),
        _ => e,
    })?;
    let program = env_dir.join("bin").join(&prebuilt.name);
    let mut hashing = Hashing::new(file.take(checked.size.saturating_add(1)));
    put_program(&mut hashing, env_dir, &program)
        .map_err(|e| io_error("cannot copy the uploaded program", &e))?;
    let sha256 = hex(&hashing.hasher.finalize());
    if (hashing.bytes, &sha256) != (checked.size, &checked.sha256) {
        return Err(changed());
    }
    // The headers of the plan were read from a file that could change under
    // the check. The copy cannot.
    let facts = elf::read_file(&program, checked.size)
        .map_err(|refusal| not_a_program(&prebuilt.path, &refusal))?;
    judge(&prebuilt.path, &facts, sandbox)?;
    if found(&facts, sha256) != *checked {
        return Err(changed());
    }
    Ok(())
}

/// Makes the environment of an uploaded program. Under the key's lock
/// `lease`, which the copy keeps until it ends, also when this call is
/// dropped.
pub(super) async fn copy_prebuilt(
    builder: &EnvBuilder,
    spec: &EnvironmentSpec,
    env_dir: &Path,
    log_path: &Path,
    sink: &LogSink,
    lease: &Lease,
) -> Result<()> {
    let (Some(prebuilt), Some(bundle)) = (&spec.prebuilt, &spec.bundle) else {
        return Err(uploaded_program_refused());
    };
    let unfinished = env_dir.to_path_buf();
    off_runtime(Some(lease), move || remove_tree(&unfinished))
        .await
        .map_err(|e| io_error("cannot remove an unfinished environment", &e))?;
    let log = |line: String| -> Result<()> {
        logs::append_line(log_path, &line)
            .map_err(|e| io_error("cannot write the build log", &e))?;
        sink.line(&line);
        Ok(())
    };
    let work = {
        let (bundle, prebuilt, env_dir) = (bundle.clone(), prebuilt.clone(), env_dir.to_path_buf());
        let (platform, lease) = (builder.platform.clone(), lease.clone());
        move || {
            let sandbox = Sandbox {
                libraries: Libraries::Root(Path::new("/")),
                arch: &platform.arch,
                libc: platform.libc.as_ref(),
            };
            let done =
                copy(&bundle, &prebuilt, &env_dir, &sandbox).and_then(|()| match only_the_program(
                    &env_dir,
                    &prebuilt.name,
                ) {
                    None => Ok(()),
                    Some(extra) => Err(Error::new(
                        ErrorCode::RestorePackageBuildFailed,
                        format!(
                            "the finished environment must hold `bin/{}` and nothing else, but \
                             it has {extra}",
                            prebuilt.name
                        ),
                    )),
                });
            drop(lease);
            done
        }
    };
    tokio::task::spawn_blocking(work).await.map_err(|e| {
        io_error(
            "the copy of the program ended early",
            &std::io::Error::other(e),
        )
    })??;
    let checked = &prebuilt.checked;
    let glibc = checked
        .glibc
        .as_ref()
        .map(|version| format!(", glibc {version}"))
        .unwrap_or_default();
    log(format!(
        "binary   {}, {} MiB, ELF {} {}{glibc}, SHA-256 {}",
        prebuilt.name,
        mib(checked.size),
        checked.arch,
        checked.linking,
        checked.sha256
    ))?;
    log("binary   uploaded: this program was not built by the Hub".to_owned())?;
    let record = EnvRecord {
        key: spec.key.clone(),
        kind: spec.kind,
        platform: builder.platform.clone(),
        interpreter: spec.interpreter.clone(),
        private_space_id: spec.private_space_id,
        built_at: now_millis(),
    };
    finish(env_dir, &record).map_err(|e| io_error("cannot finish the environment", &e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll, Waker};

    /// A dropped `prepare` polls it once and cleans up on the spot when it
    /// is ready: beside a copy that still writes.
    #[test]
    fn a_cut_off_copy_is_not_cleaned_up_from_the_drop() {
        let mut context = Context::from_waker(Waker::noop());
        let mut discard = nothing_to_discard();
        assert!(discard.as_mut().poll(&mut context).is_pending());
        // The task that waited for the copy goes on at once.
        assert!(matches!(
            discard.as_mut().poll(&mut context),
            Poll::Ready(Ok(()))
        ));
    }
}
