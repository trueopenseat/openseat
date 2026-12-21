//! A program's ELF headers, read without running the file (RS1).
//!
//! The Hub reads a bundle's program and a sandbox's C library to learn what
//! machine they are for, how they are linked and which glibc they need or
//! define. Every function here is pure: it reads bytes or a file and never
//! runs anything. A file is read through `object`'s cache, so only the
//! ranges the headers, the program headers, the dynamic section, its string
//! table and the version tables occupy are touched. A program without
//! section headers shows no needed libraries and no glibc need.

use object::LittleEndian;
use object::elf;
use object::read::ReadCache;
use object::read::ReadRef;
use object::read::StringTable;
use object::read::elf::{Dyn, FileHeader, ProgramHeader};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

type Header = elf::FileHeader64<LittleEndian>;
const LE: LittleEndian = LittleEndian;

/// The glibc version `2.39` as two numbers. A patch number (`2.2.5`) is
/// dropped: glibc names its versions by the minor number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GlibcVersion {
    pub major: u32,
    pub minor: u32,
}

impl fmt::Display for GlibcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl GlibcVersion {
    /// `GLIBC_2.39` and `2.39` are versions. `GLIBC_PRIVATE` is not.
    pub fn parse(text: &str) -> Option<GlibcVersion> {
        let text = text.strip_prefix("GLIBC_").unwrap_or(text);
        let mut parts = text.split('.');
        let major = number(parts.next()?)?;
        let minor = number(parts.next()?)?;
        if let Some(patch) = parts.next() {
            number(patch)?;
        }
        if parts.next().is_some() {
            return None;
        }
        Some(GlibcVersion { major, minor })
    }
}

fn number(part: &str) -> Option<u32> {
    if part.is_empty() || part.len() > 9 || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// See [`GlibcVersion::parse`].
pub fn parse(text: &str) -> Option<GlibcVersion> {
    GlibcVersion::parse(text)
}

/// How a program is linked. `Static` is type `EXEC` without an interpreter;
/// `StaticPie` is type `DYN` without one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Linking {
    Static,
    StaticPie,
    Dynamic { interpreter: String },
}

/// What the headers of a program say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElfFacts {
    pub machine: u16,
    pub arch: Option<&'static str>,
    pub linking: Linking,
    /// The `DT_NEEDED` names, in file order.
    pub needed: Vec<String>,
    /// The highest `GLIBC_2.x` of the version needs.
    pub glibc_needed: Option<GlibcVersion>,
    pub size: u64,
}

/// Why a file is not a program the Hub can use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElfRefusal {
    TooLarge { size: u64, max: u64 },
    NotRegular,
    Empty,
    LfsPointer,
    Script,
    NotElf,
    Truncated,
    Not64Bit,
    BigEndian,
    ObjectFile,
    Core,
    NoEntry,
    Unreadable(String),
}

impl ElfRefusal {
    /// One sentence of what the file is.
    pub fn says(&self) -> String {
        match self {
            ElfRefusal::TooLarge { size, max } => {
                format!("The file is {size} bytes, and the limit is {max} bytes.")
            }
            ElfRefusal::NotRegular => {
                "The path is a link, a directory or a special file, not a regular file.".into()
            }
            ElfRefusal::Empty => "The file is empty.".into(),
            ElfRefusal::LfsPointer => {
                "The file is a Git LFS pointer, not the program. Fetch the real file.".into()
            }
            ElfRefusal::Script => "The file is a script, not a compiled program.".into(),
            ElfRefusal::NotElf => "The file is not an ELF program.".into(),
            ElfRefusal::Truncated => "The file is cut short or its tables are wrong.".into(),
            ElfRefusal::Not64Bit => "The file is a 32-bit program, and only 64-bit is used.".into(),
            ElfRefusal::BigEndian => {
                "The file is a big-endian program, and only little-endian is used.".into()
            }
            ElfRefusal::ObjectFile => "The file is an object file, not a linked program.".into(),
            ElfRefusal::Core => "The file is a core dump, not a program.".into(),
            ElfRefusal::NoEntry => "The file has no entry point, so it is not a program.".into(),
            ElfRefusal::Unreadable(why) => format!("The file cannot be read: {why}."),
        }
    }
}

const LFS_HEAD: &[u8] = b"version https://git-lfs.github.com/spec/v1";

/// `read_bytes` and `read_file` share this one function.
fn facts<'a, R: ReadRef<'a>>(data: R) -> Result<ElfFacts, ElfRefusal> {
    let unreadable = |_: ()| ElfRefusal::Unreadable("the read failed".into());
    let size = data.len().map_err(unreadable)?;
    if size == 0 {
        return Err(ElfRefusal::Empty);
    }
    let head = data
        .read_bytes_at(0, size.min(64))
        .map_err(|()| ElfRefusal::Unreadable("the read failed".into()))?;
    if head.starts_with(LFS_HEAD) {
        return Err(ElfRefusal::LfsPointer);
    }
    if head.starts_with(b"#!") {
        return Err(ElfRefusal::Script);
    }
    if head.len() < 4 || head[..4] != *b"\x7fELF" {
        return Err(ElfRefusal::NotElf);
    }
    if head.len() < 6 {
        return Err(ElfRefusal::Truncated);
    }
    match head[4] {
        elf::ELFCLASS64 => {}
        elf::ELFCLASS32 => return Err(ElfRefusal::Not64Bit),
        _ => return Err(ElfRefusal::NotElf),
    }
    match head[5] {
        elf::ELFDATA2LSB => {}
        elf::ELFDATA2MSB => return Err(ElfRefusal::BigEndian),
        _ => return Err(ElfRefusal::NotElf),
    }
    let bad = |_| ElfRefusal::Truncated;
    let header = Header::parse(data).map_err(bad)?;
    let e_type = header.e_type(LE);
    match e_type {
        elf::ET_REL => return Err(ElfRefusal::ObjectFile),
        elf::ET_CORE => return Err(ElfRefusal::Core),
        elf::ET_EXEC | elf::ET_DYN => {}
        other => {
            return Err(ElfRefusal::Unreadable(format!(
                "the file type {other} is not a program"
            )));
        }
    }
    if header.e_entry(LE) == 0 {
        return Err(ElfRefusal::NoEntry);
    }
    let machine = header.e_machine(LE);
    let mut interpreter = None;
    for ph in header.program_headers(LE, data).map_err(bad)? {
        if let Some(path) = ph.interpreter(LE, data).map_err(bad)? {
            interpreter = Some(String::from_utf8_lossy(path).into_owned());
            break;
        }
    }
    let linking = match interpreter {
        Some(interpreter) => Linking::Dynamic { interpreter },
        None if e_type == elf::ET_EXEC => Linking::Static,
        None => Linking::StaticPie,
    };
    let sections = header.sections(LE, data).map_err(bad)?;
    let mut needed = Vec::new();
    if let Some((dynamic, link)) = sections.dynamic(LE, data).map_err(bad)? {
        let strings = sections.strings(LE, data, link).map_err(bad)?;
        for entry in dynamic {
            match entry.tag32(LE) {
                Some(elf::DT_NULL) => break,
                Some(elf::DT_NEEDED) => {
                    let name = entry
                        .val32(LE)
                        .and_then(|offset| strings.get(offset).ok())
                        .ok_or(ElfRefusal::Truncated)?;
                    needed.push(String::from_utf8_lossy(name).into_owned());
                }
                _ => {}
            }
        }
    }
    let mut glibc_needed: Option<GlibcVersion> = None;
    if let Some((mut needs, link)) = sections.gnu_verneed(LE, data).map_err(bad)? {
        let strings = sections.strings(LE, data, link).map_err(bad)?;
        while let Some((_, mut aux)) = needs.next().map_err(bad)? {
            while let Some(aux) = aux.next().map_err(bad)? {
                let name = aux.name(LE, strings).map_err(bad)?;
                glibc_needed = glibc_needed.max(glibc_name(name));
            }
        }
    }
    Ok(ElfFacts {
        machine,
        arch: arch_name(machine),
        linking,
        needed,
        glibc_needed,
        size,
    })
}

fn glibc_name(name: &[u8]) -> Option<GlibcVersion> {
    let text = std::str::from_utf8(name).ok()?;
    text.starts_with("GLIBC_")
        .then(|| GlibcVersion::parse(text))
        .flatten()
}

/// Read the facts of a program held in memory.
pub fn read_bytes(bytes: &[u8]) -> Result<ElfFacts, ElfRefusal> {
    facts(bytes)
}

/// Read the facts of a file. It is opened without following a link, must be
/// a regular file, and is refused above `max` bytes before anything is read.
pub fn read_file(path: &Path, max: u64) -> Result<ElfFacts, ElfRefusal> {
    let file = open_regular(path)?;
    read_reader(file, max)
}

fn open_regular(path: &Path) -> Result<std::fs::File, ElfRefusal> {
    // `O_NONBLOCK`: opening a named pipe must not wait for a writer.
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(code) if code == rustix::io::Errno::LOOP.raw_os_error() => ElfRefusal::NotRegular,
            Some(code) if code == rustix::io::Errno::NXIO.raw_os_error() => ElfRefusal::NotRegular,
            _ => ElfRefusal::Unreadable(e.kind().to_string()),
        })?;
    let meta = file
        .metadata()
        .map_err(|e| ElfRefusal::Unreadable(e.kind().to_string()))?;
    if !meta.is_file() {
        return Err(ElfRefusal::NotRegular);
    }
    Ok(file)
}

fn read_reader<R: Read + Seek>(mut reader: R, max: u64) -> Result<ElfFacts, ElfRefusal> {
    let size = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| ElfRefusal::Unreadable(e.kind().to_string()))?;
    if size > max {
        return Err(ElfRefusal::TooLarge { size, max });
    }
    let cache = ReadCache::new(reader);
    facts(&cache)
}

/// The names of `std::env::consts::ARCH` for an ELF machine number.
pub fn arch_name(machine: u16) -> Option<&'static str> {
    match machine {
        62 => Some("x86_64"),
        183 => Some("aarch64"),
        243 => Some("riscv64"),
        21 => Some("powerpc64"),
        22 => Some("s390x"),
        258 => Some("loongarch64"),
        _ => None,
    }
}

/// The glibc loader a dynamic program of this architecture names.
pub fn glibc_loader(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" => Some("/lib64/ld-linux-x86-64.so.2"),
        "aarch64" => Some("/lib/ld-linux-aarch64.so.1"),
        "riscv64" => Some("/lib/ld-linux-riscv64-lp64d.so.1"),
        "powerpc64" => Some("/lib64/ld64.so.2"),
        "s390x" => Some("/lib/ld64.so.1"),
        "loongarch64" => Some("/lib64/ld-linux-loongarch-lp64d.so.1"),
        _ => None,
    }
}

/// Where a Linux system keeps its libraries, first choice first.
pub fn library_dirs(arch: &str) -> Vec<String> {
    let triple = match arch {
        "powerpc64" => "powerpc64le-linux-gnu".to_string(),
        other => format!("{other}-linux-gnu"),
    };
    vec![
        format!("/lib/{triple}"),
        format!("/usr/lib/{triple}"),
        "/lib64".into(),
        "/usr/lib64".into(),
        "/lib".into(),
        "/usr/lib".into(),
    ]
}

/// The highest `GLIBC_2.x` that the version definitions of a `libc.so.6`
/// define.
pub fn glibc_defined(bytes: &[u8]) -> Option<GlibcVersion> {
    let header = Header::parse(bytes).ok()?;
    let sections = header.sections(LE, bytes).ok()?;
    let (mut defs, link) = sections.gnu_verdef(LE, bytes).ok()??;
    let strings: StringTable<'_> = sections.strings(LE, bytes, link).ok()?;
    let mut best = None;
    while let Ok(Some((_, mut aux))) = defs.next() {
        while let Ok(Some(aux)) = aux.next() {
            if let Ok(name) = aux.name(LE, strings) {
                best = best.max(glibc_name(name));
            }
        }
    }
    best
}

/// The largest C library read from a sandbox.
const LIBC_MAX: u64 = 16 * 1024 * 1024;

/// The first `libc.so.6` under `root` in the library directories, and the
/// glibc version it defines. `None` when there is none, or when it defines
/// no `GLIBC_2.x` (a musl system).
///
/// Each candidate is opened with `openat2` and `RESOLVE_IN_ROOT` relative
/// to `root`, so every link on the way, a directory link and `..` included,
/// is followed as the sandbox would follow it and can never leave `root`.
/// A kernel before 5.6 has no `openat2` (`ENOSYS`): then nothing is found.
/// There is no fallback to a walk of the path, because that walk could read
/// the host's library and report the host's version.
pub fn sandbox_glibc(root: &Path, arch: &str) -> Option<(PathBuf, GlibcVersion)> {
    let root_fd = rustix::fs::open(
        root,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .ok()?;
    for dir in library_dirs(arch) {
        let relative = Path::new(dir.trim_start_matches('/')).join("libc.so.6");
        let Some(bytes) = read_in_root(&root_fd, &relative, LIBC_MAX) else {
            continue;
        };
        if let Some(version) = glibc_defined(&bytes) {
            return Some((root.join(relative), version));
        }
    }
    None
}

fn read_in_root(root: &impl std::os::fd::AsFd, relative: &Path, max: u64) -> Option<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, ResolveFlags};
    let fd = rustix::fs::openat2(
        root,
        relative,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
    )
    .ok()?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests;
