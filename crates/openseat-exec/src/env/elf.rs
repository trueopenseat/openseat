//! A program's ELF headers, read without running the file (RS1, D5).
//!
//! The Hub reads a bundle's program and a sandbox's C library to learn what
//! machine they are for, how they are linked and which glibc they need or
//! define. Every function here is pure: it reads bytes or a file and never
//! runs anything. A file is read through `object`'s cache, so only the
//! ranges the headers, the dynamic segment, its strings and its version
//! needs occupy are touched, and each of them is bounded.
//!
//! A publisher controls every byte of a program. What it needs is therefore
//! found as the kernel and glibc's loader find it: by address, through the
//! `PT_LOAD` segments, from `PT_DYNAMIC`. Section headers are not read,
//! as no loader reads them and a file may have none, or false ones. Where a
//! file could show the loader something else than it shows the Hub, it is
//! refused as [`ElfRefusal::Truncated`].

use object::LittleEndian;
use object::elf;
use object::read::ReadCache;
use object::read::ReadRef;
use object::read::StringTable;
use object::read::elf::FileHeader;
use openseat_shim::beneath::{self, OpenError};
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
    /// The first need of glibc that is no version the Hub knows, such as
    /// `GLIBC_PRIVATE`: whether the sandbox meets it cannot be said.
    pub glibc_unknown: Option<String>,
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
    let segments = Segments::read(header, data, size)?;
    let linking = match segments.interpreter()? {
        Some(interpreter) => Linking::Dynamic { interpreter },
        None if e_type == elf::ET_EXEC => Linking::Static,
        None => Linking::StaticPie,
    };
    // Without a loader nothing looks for libraries.
    let needs = match linking {
        Linking::Dynamic { .. } => segments.needs(e_type)?,
        Linking::Static | Linking::StaticPie => Needs::default(),
    };
    Ok(ElfFacts {
        machine,
        arch: arch_name(machine),
        linking,
        needed: needs.libraries,
        glibc_needed: needs.glibc,
        glibc_unknown: needs.unknown,
        size,
    })
}

/// The size of a program header, and the most of them: the kernel starts no
/// program whose table is larger than 64 KiB.
const HEADER_SIZE: u64 = 56;
const MAX_HEADERS: u64 = 65_536 / HEADER_SIZE;
/// The longest path of a loader the kernel reads, its NUL included.
const MAX_INTERPRETER: u64 = 4096;
/// The most entries of the dynamic table, and of the version needs.
const MAX_ENTRIES: usize = 4096;
/// The longest name of a library or a version.
const MAX_NAME: u64 = 1024;
/// The smallest page: segments are mapped in whole pages.
const PAGE: u64 = 4096;

/// A `PT_LOAD` segment: `filled` bytes of the file at `offset` are mapped at
/// `address`, and its pages are those from `first` to before `last`.
struct Load {
    address: u64,
    offset: u64,
    filled: u64,
    first: u64,
    last: u64,
}

/// The program headers of a file, checked against its size.
struct Segments<R> {
    data: R,
    /// Where the table of program headers is in the file, and its length.
    table: (u64, u64),
    loads: Vec<Load>,
    /// The first `PT_INTERP`, which the kernel takes: offset and size.
    interpreter: Option<(u64, u64)>,
    /// The address of each `PT_DYNAMIC`.
    dynamic: Vec<u64>,
    /// The address of each `PT_PHDR`, and whether it comes before the first
    /// `PT_DYNAMIC`.
    own: Vec<(u64, bool)>,
}

/// What a dynamic program needs of the sandbox.
#[derive(Default)]
struct Needs {
    libraries: Vec<String>,
    glibc: Option<GlibcVersion>,
    unknown: Option<String>,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

impl<'a, R: ReadRef<'a>> Segments<R> {
    fn read(header: &Header, data: R, size: u64) -> Result<Self, ElfRefusal> {
        let count = u64::from(header.e_phnum(LE));
        if u64::from(header.e_phentsize(LE)) != HEADER_SIZE || count > MAX_HEADERS {
            return Err(ElfRefusal::Truncated);
        }
        let table = (header.e_phoff(LE), count * HEADER_SIZE);
        let bytes = data
            .read_bytes_at(table.0, table.1)
            .map_err(|()| ElfRefusal::Truncated)?;
        let mut segments = Segments {
            data,
            table,
            loads: Vec::new(),
            interpreter: None,
            dynamic: Vec::new(),
            own: Vec::new(),
        };
        for row in bytes.chunks_exact(HEADER_SIZE as usize) {
            segments.add(row, size).ok_or(ElfRefusal::Truncated)?;
        }
        // Nothing would be mapped: the kernel cannot start it.
        if segments.loads.is_empty() {
            return Err(ElfRefusal::Truncated);
        }
        Ok(segments)
    }

    /// Takes one program header; `None` when it is not one of a whole file.
    fn add(&mut self, row: &[u8], size: u64) -> Option<()> {
        let (offset, address) = (u64_at(row, 8)?, u64_at(row, 16)?);
        let (filled, memory) = (u64_at(row, 32)?, u64_at(row, 40)?);
        match u32_at(row, 0)? {
            elf::PT_LOAD => {
                // A file that was cut short ends within a segment.
                if filled > memory || offset.checked_add(filled)? > size {
                    return None;
                }
                self.loads.push(Load {
                    address,
                    offset,
                    filled,
                    first: address - address % PAGE,
                    last: address
                        .checked_add(memory)?
                        .checked_next_multiple_of(PAGE)?,
                });
            }
            elf::PT_INTERP if self.interpreter.is_none() => {
                self.interpreter = Some((offset, filled));
            }
            elf::PT_DYNAMIC => self.dynamic.push(address),
            elf::PT_PHDR => self.own.push((address, self.dynamic.is_empty())),
            _ => {}
        }
        Some(())
    }

    /// The loader the kernel would start, as the kernel reads it.
    fn interpreter(&self) -> Result<Option<String>, ElfRefusal> {
        let Some((offset, size)) = self.interpreter else {
            return Ok(None);
        };
        if !(2..=MAX_INTERPRETER).contains(&size) {
            return Err(ElfRefusal::Truncated);
        }
        let path = self
            .data
            .read_bytes_at(offset, size)
            .ok()
            .filter(|path| path.last() == Some(&0))
            .and_then(|path| path.split(|b| *b == 0).next())
            .ok_or(ElfRefusal::Truncated)?;
        Ok(Some(String::from_utf8_lossy(path).into_owned()))
    }

    /// Where the byte at `address` is in the file, and how many bytes from
    /// there are the file's too. `None` where the file has none, and where
    /// two segments share the page: the later one replaces the earlier in
    /// memory, so the file does not say what is there.
    fn place(&self, address: u64) -> Option<(u64, u64)> {
        let mut found = None;
        let mut next = u64::MAX;
        for load in &self.loads {
            if (load.first..load.last).contains(&address) {
                if found.is_some() {
                    return None;
                }
                let within = address.checked_sub(load.address)?;
                let left = load.filled.checked_sub(within).filter(|left| *left > 0)?;
                found = Some((load.offset + within, left));
            } else if load.first > address {
                next = next.min(load.first - address);
            }
        }
        found.map(|(offset, left)| (offset, left.min(next)))
    }

    /// `size` bytes at `address`.
    fn bytes(&self, address: u64, size: u64) -> Option<&'a [u8]> {
        let (offset, _) = self.place(address).filter(|(_, left)| *left >= size)?;
        self.data.read_bytes_at(offset, size).ok()
    }

    /// The text at `address`, without its NUL.
    fn text(&self, address: u64) -> Option<&'a [u8]> {
        let (offset, left) = self.place(address)?;
        let bytes = self
            .data
            .read_bytes_at(offset, left.min(MAX_NAME + 1))
            .ok()?;
        let end = bytes.iter().position(|b| *b == 0)?;
        bytes.get(..end)
    }

    /// The address at which the kernel shows the loader the program headers.
    /// Before Linux 5.18 it counts from the first segment, since then from
    /// the last one that holds them. `None` unless every way to count gives
    /// one address, and what is there is the table that was read.
    fn table_address(&self) -> Option<u64> {
        let (offset, size) = self.table;
        let shown = |load: &Load| {
            let address = load.address.wrapping_sub(load.offset).wrapping_add(offset);
            self.place(address)
                .is_some_and(|(at, left)| at == offset && left >= size)
                .then_some(address)
        };
        let holds = |load: &&Load| {
            offset
                .checked_sub(load.offset)
                .is_some_and(|within| within < load.filled)
        };
        let address = shown(self.loads.first()?)?;
        let mut holding = self.loads.iter().filter(holds).peekable();
        holding.peek()?;
        holding
            .all(|load| shown(load) == Some(address))
            .then_some(address)
    }

    /// Whether the loader finds the dynamic table at the address its header
    /// gives. It takes the distance from `PT_PHDR`'s address to the one the
    /// kernel shows as the program's own, for the headers after `PT_PHDR`.
    /// A program at no fixed place must have one.
    fn is_where_it_says(&self, e_type: u16) -> bool {
        let Some(table) = self.table_address() else {
            return false;
        };
        match self.own[..] {
            [] => e_type == elf::ET_EXEC,
            [(address, first)] => first && address == table,
            _ => false,
        }
    }

    /// The names of the libraries the loader must find, and the glibc
    /// versions it must find in them.
    fn needs(&self, e_type: u16) -> Result<Needs, ElfRefusal> {
        let [dynamic] = self.dynamic[..] else {
            return Err(ElfRefusal::Truncated);
        };
        if !self.is_where_it_says(e_type) {
            return Err(ElfRefusal::Truncated);
        }
        self.read_needs(dynamic).ok_or(ElfRefusal::Truncated)
    }

    fn read_needs(&self, dynamic: u64) -> Option<Needs> {
        // The loader reads to `DT_NULL`, whatever size the header gives.
        // Of a tag that comes twice it uses the last.
        let (offset, left) = self.place(dynamic)?;
        let table = self
            .data
            .read_bytes_at(offset, left.min(16 * MAX_ENTRIES as u64))
            .ok()?;
        let (mut names, mut strings, mut versions) = (Vec::new(), None, None);
        let mut ended = false;
        for entry in table.chunks_exact(16) {
            let (tag, value) = (u64_at(entry, 0)?, u64_at(entry, 8)?);
            // Every tag of interest fits 32 bits; a larger one is none.
            match u32::try_from(tag).unwrap_or(u32::MAX) {
                elf::DT_NULL => {
                    ended = true;
                    break;
                }
                // A filter's library is loaded as a needed one is.
                elf::DT_NEEDED | elf::DT_FILTER => names.push(value),
                elf::DT_STRTAB => strings = Some(value),
                elf::DT_VERNEED => versions = Some(value),
                _ => {}
            }
        }
        if !ended {
            return None;
        }
        if let Some(strings) = strings {
            self.place(strings)?;
        }
        let text = |at: u64| self.text(strings?.checked_add(at)?);
        let mut needs = Needs {
            libraries: names
                .into_iter()
                .map(|at| Some(String::from_utf8_lossy(text(at)?).into_owned()))
                .collect::<Option<Vec<_>>>()?,
            ..Needs::default()
        };
        let Some(mut need) = versions else {
            return Some(needs);
        };
        // Both chains go on until an offset of zero: the loader does not
        // look at the counts beside them.
        let mut left = MAX_ENTRIES;
        loop {
            left = left.checked_sub(1)?;
            let entry = self.bytes(need, 16)?;
            if u16_at(entry, 0)? != 1 {
                return None;
            }
            let mut version = need.checked_add(u32_at(entry, 8)?.into())?;
            loop {
                left = left.checked_sub(1)?;
                let entry = self.bytes(version, 16)?;
                let name = text(u32_at(entry, 8)?.into())?;
                // The loader starts a program without a version marked weak.
                if u16_at(entry, 4)? & elf::VER_FLG_WEAK == 0 {
                    match glibc_need(name) {
                        Ok(version) => needs.glibc = needs.glibc.max(version),
                        Err(name) => {
                            needs.unknown.get_or_insert(name);
                        }
                    }
                }
                match u32_at(entry, 12)? {
                    0 => break,
                    next => version = version.checked_add(next.into())?,
                }
            }
            match u32_at(entry, 12)? {
                0 => return Some(needs),
                next => need = need.checked_add(next.into())?,
            }
        }
    }
}

/// The glibc version a version need asks for. `None` for a need of another
/// library's versions; the name itself when it is glibc's and no version.
fn glibc_need(name: &[u8]) -> Result<Option<GlibcVersion>, String> {
    // The mark of packed relative relocations, which glibc reads and
    // defines since 2.36.
    if name == b"GLIBC_ABI_DT_RELR" {
        return Ok(Some(GlibcVersion {
            major: 2,
            minor: 36,
        }));
    }
    if !name.starts_with(b"GLIBC_") {
        return Ok(None);
    }
    glibc_name(name)
        .map(Some)
        .ok_or_else(|| String::from_utf8_lossy(name).into_owned())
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

/// Read the facts of an open file, as [`read_file`] does.
pub(crate) fn read_open(file: &std::fs::File, max: u64) -> Result<ElfFacts, ElfRefusal> {
    read_reader(file, max)
}

fn read_reader<R: Read + Seek>(mut reader: R, max: u64) -> Result<ElfFacts, ElfRefusal> {
    let size = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| ElfRefusal::Unreadable(e.kind().to_string()))?;
    if size > max {
        return Err(ElfRefusal::TooLarge { size, max });
    }
    let cache = ReadCache::new(reader);
    let facts = facts(&cache)?;
    // The size is taken a second time by the reader below: a file that grew
    // in between was not measured.
    if facts.size != size {
        return Err(ElfRefusal::Unreadable(
            "its size changed while it was read".into(),
        ));
    }
    Ok(facts)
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

/// The architecture of the 64-bit file whose first bytes are `bytes`, or
/// `None` when they are not the head of one.
pub(crate) fn read_arch(bytes: &[u8]) -> Option<&'static str> {
    let is_elf = bytes.starts_with(b"\x7fELF")
        && bytes.get(4) == Some(&elf::ELFCLASS64)
        && bytes.get(5) == Some(&elf::ELFDATA2LSB);
    is_elf.then(|| u16_at(bytes, 18).and_then(arch_name))?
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

/// The most names of version definitions read from a C library. glibc has
/// about a hundred.
const MAX_DEFINED: usize = 1024;

/// The highest `GLIBC_2.x` that the version definitions of a `libc.so.6`
/// define. The library is the host's or an image's, not a publisher's: its
/// section headers are used. An image's may still be made to mislead, and
/// its definitions can lead to themselves, so at most [`MAX_DEFINED`] names
/// are read.
pub fn glibc_defined(bytes: &[u8]) -> Option<GlibcVersion> {
    let header = Header::parse(bytes).ok()?;
    let sections = header.sections(LE, bytes).ok()?;
    let (mut defs, link) = sections.gnu_verdef(LE, bytes).ok()??;
    let strings: StringTable<'_> = sections.strings(LE, bytes, link).ok()?;
    let mut best = None;
    let mut read = 0;
    while let Ok(Some((_, mut aux))) = defs.next() {
        // A definition without a name counts as well.
        read += 1;
        while let Ok(Some(aux)) = aux.next() {
            read += 1;
            if read > MAX_DEFINED {
                return best;
            }
            if let Ok(name) = aux.name(LE, strings) {
                best = best.max(glibc_name(name));
            }
        }
        if read > MAX_DEFINED {
            return best;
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
/// Each candidate is opened by [`beneath::open_in_root`], so every link on
/// the way, a directory link and `..` included, is followed as the sandbox
/// would follow it and can never leave `root`: the kernel is never asked
/// for more than one name in a directory below `root`. An ordinary walk of
/// the path could read the host's library and report the host's version;
/// `openat2` with `RESOLVE_IN_ROOT` could not, but systemd answers it with
/// ENOSYS in the Hub's own unit (`RestrictSUIDSGID=yes`).
///
/// A candidate that the system does not let the Hub read is passed over
/// like one that is not there, and the Hub's log says so.
pub fn sandbox_glibc(root: &Path, arch: &str) -> Option<(PathBuf, GlibcVersion)> {
    let root_fd = open_root(root)?;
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

fn open_root(root: &Path) -> Option<std::os::fd::OwnedFd> {
    rustix::fs::open(
        root,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| not_read(root, &e))
    .ok()
}

/// Says that something of the sandbox could not be looked at. What follows
/// from it is that a program is refused for a library that may be there.
fn not_read(path: &Path, error: &dyn fmt::Display) {
    tracing::warn!(
        path = %path.display(),
        "the C library and the libraries of the sandbox could not be looked at: {error}"
    );
}

/// A regular file beneath `root`, opened as [`sandbox_glibc`] says.
fn open_in_root(root: &impl std::os::fd::AsFd, relative: &Path) -> Option<std::fs::File> {
    match beneath::open_in_root(root, relative) {
        Ok(file) => Some(file.into()),
        Err(error) => {
            if matches!(error, OpenError::System { .. }) {
                not_read(relative, &error);
            }
            None
        }
    }
}

fn read_in_root(root: &impl std::os::fd::AsFd, relative: &Path, max: u64) -> Option<Vec<u8>> {
    let file = open_in_root(root, relative)?;
    if file.metadata().ok()?.len() > max {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Whether `path`, an absolute path of the sandbox, is a file in it.
pub(crate) fn sandbox_has(root: &Path, path: &str) -> bool {
    open_root(root)
        .and_then(|root| open_in_root(&root, Path::new(path.trim_start_matches('/'))))
        .is_some()
}

/// Whether the loader finds the library `name` in the sandbox's library
/// directories: a 64-bit library of `arch`. Another one of the name, such
/// as a 32-bit one, is passed over, as the loader does. A name that is a
/// path is never found.
pub(crate) fn sandbox_has_library(root: &Path, arch: &str, name: &str) -> bool {
    if name.is_empty() || name.contains('/') {
        return false;
    }
    let Some(root) = open_root(root) else {
        return false;
    };
    library_dirs(arch).iter().any(|dir| {
        let relative = Path::new(dir.trim_start_matches('/')).join(name);
        let mut head = [0u8; 20];
        open_in_root(&root, &relative)
            .and_then(|mut file| file.read_exact(&mut head).ok())
            .is_some()
            && read_arch(&head) == Some(arch)
    })
}

#[cfg(test)]
pub(crate) mod tests;
