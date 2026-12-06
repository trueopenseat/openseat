//! `shim probe`: the attempts of the protection probes, run as a space's
//! id in a container of the kind (4.3-F reads them).
//!
//! ```text
//! shim probe ids <dir>             the process's ids and the owner of <dir>
//! shim probe open <path>...        each path opened for reading, and what it is
//! shim probe write <dir>...        in each directory, a new file of a random name made, then removed
//! shim probe alloc <MiB>           that much memory allocated and touched
//! shim probe fork <n>              n processes started and held
//! shim probe cpu                   the cgroup's `cpu.max`
//! shim probe connect <socket>...   each Unix socket connected to
//! shim probe net <addr:port>...    each address connected to, 3 s at most
//! shim probe links                 the network interfaces the container has
//! shim probe userns                unshare(0), then unshare(CLONE_NEWUSER)
//! shim probe limits                the soft and hard limits of open files and processes
//! shim probe sleep <s>             stays alive that many seconds (60 at most), answering first
//! shim probe labels <socket>...    the container's labels read from inside: `/run/.containerenv`
//!                                  holding `openseat.`, then each socket of the runtime's API
//! ```
//!
//! `--out <file>` before the mode appends the object to that file instead
//! (opened with `O_WRONLY | O_APPEND | O_NOFOLLOW`): a probe container's
//! log driver is `none`, so the Hub reads the answer from a file of its
//! own that the container has mounted (4.3-F). `userns` tells the kind's
//! seccomp filter from Podman's default: the kind's refuses `unshare`
//! whatever its flags, Podman's allows `unshare(0)`.
//!
//! Each prints one JSON object on standard output and ends with 0; an
//! attempt that is refused is a result, not a failure. Arguments it does
//! not understand end it with 2. Each attempt says what the kernel
//! answered, not what that means: `ok`, and on failure `errno` (the
//! number) and `errno_name` (such as `EROFS`), beside the message. No
//! link is followed, in any component of a path: `open`, `write` and
//! `ids` resolve their paths with `openat2(RESOLVE_NO_SYMLINKS)` (one
//! component at a time with `O_NOFOLLOW` on a kernel without `openat2`),
//! and a link anywhere is refused with `ELOOP` and `"refused":"link"`
//! (`"dir_refused":"link"` for `ids`). `open` also uses `O_NONBLOCK`, so a
//! pipe is a result. `write` makes its own file, `.openseat-probe-<32 hex
//! digits>`, with `O_CREAT | O_EXCL | O_NOFOLLOW` in a directory opened
//! with `O_DIRECTORY | O_NOFOLLOW`, and removes it through that directory:
//! nothing the image put at a name can stand in for the answer, and only
//! `EROFS` from the kernel means a read-only file system.
//!
//! Which answers come from the kernel alone, and which the image or a
//! process in the container could shape, is listed in
//! `docs/platforms.md` ("The shim").

use crate::json;
use rustix::fs::{FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::process::{Command, Stdio};
use std::time::Duration;

const USAGE: &str = "`probe` takes [--out <file>] and `ids <dir>`, `open <path>...`, \
    `write <dir>...`, `alloc <MiB>`, `fork <n>`, `cpu`, `connect <socket>...`, \
    `net <addr:port>...`, `links`, `userns`, `limits`, `sleep <s>` or `labels <socket>...`";

/// Where the answer goes when `--out` names a file.
static OUT: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// The most memory `alloc` takes: 64 GiB.
const MAX_ALLOC_MIB: usize = 64 * 1024;
/// The most processes `fork` starts.
const MAX_FORK: usize = 4096;
/// The longest `sleep`.
const MAX_SLEEP: u64 = 60;
/// Where Podman tells a container about itself.
const CONTAINERENV: &str = "/run/.containerenv";

/// The fields of a failure: the error number and its name when the kernel
/// gave one, and the message.
fn error_fields(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => format!(
            ",\"errno\":{n},\"errno_name\":{},\"error\":{}{}",
            json::string(&format!("{:?}", nix::errno::Errno::from_raw(n))),
            json::string(&e.to_string()),
            if n == Errno::LOOP.raw_os_error() {
                ",\"refused\":\"link\""
            } else {
                ""
            }
        ),
        None => format!(",\"errno\":null,\"error\":{}", json::string(&e.to_string())),
    }
}

/// One attempt: on success the fields it adds (each starting with `,`).
fn result(target: &str, outcome: std::io::Result<String>) -> String {
    match outcome {
        Ok(fields) => format!(
            "{{\"target\":{},\"ok\":true{fields}}}",
            json::string(target)
        ),
        Err(e) => format!(
            "{{\"target\":{},\"ok\":false{}}}",
            json::string(target),
            error_fields(&e)
        ),
    }
}

/// What a file is, by its mode.
fn kind(mode: u32) -> &'static str {
    match FileType::from_raw_mode(mode) {
        FileType::RegularFile => "file",
        FileType::Directory => "directory",
        FileType::Symlink => "link",
        FileType::Fifo => "fifo",
        FileType::Socket => "socket",
        FileType::CharacterDevice => "character device",
        FileType::BlockDevice => "block device",
        _ => "unknown",
    }
}

fn print(mode: &str, fields: &str) -> u8 {
    let line = format!("{{\"probe\":{}{fields}}}\n", json::string(mode));
    match OUT.get() {
        Some(mut file) => {
            use std::io::Write;
            if let Err(e) = file.write_all(line.as_bytes()) {
                eprintln!("openseat-shim: cannot write the probe's answer: {e}");
                return 1;
            }
        }
        None => print!("{line}"),
    }
    0
}

/// Opens `--out`'s file for appending, never following a link.
fn open_out(path: &OsString) -> std::io::Result<std::fs::File> {
    let fd = rustix::fs::open(
        path.as_os_str(),
        OFlags::WRONLY | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}

fn each(mode: &str, targets: &[OsString], attempt: impl Fn(&str) -> std::io::Result<String>) -> u8 {
    if targets.is_empty() {
        eprintln!("openseat-shim: `{mode}` needs at least one target; {USAGE}");
        return 2;
    }
    let results: Vec<String> = targets
        .iter()
        .map(|t| {
            let t = t.to_string_lossy();
            result(&t, attempt(&t))
        })
        .collect();
    print(mode, &format!(",\"results\":[{}]", results.join(",")))
}

/// Runs `probe`.
pub fn run(args: &[OsString]) -> u8 {
    let args = match args {
        [flag, file, rest @ ..] if flag == "--out" => {
            match open_out(file) {
                Ok(out) => {
                    let _ = OUT.set(out);
                }
                Err(e) => {
                    eprintln!(
                        "openseat-shim: cannot open {} for the probe's answer: {e}",
                        file.to_string_lossy()
                    );
                    return 1;
                }
            }
            rest
        }
        _ => args,
    };
    let Some((mode, rest)) = args.split_first() else {
        eprintln!("openseat-shim: `probe` needs a mode; {USAGE}");
        return 2;
    };
    match (mode.to_str(), rest) {
        (Some("ids"), [dir]) => ids(&dir.to_string_lossy()),
        (Some("open"), targets) => each("open", targets, open),
        (Some("write"), targets) => each("write", targets, write),
        (Some("alloc"), [mib]) => match mib.to_str().and_then(|t| t.parse::<usize>().ok()) {
            Some(mib) if mib <= MAX_ALLOC_MIB => alloc(mib),
            _ => {
                eprintln!("openseat-shim: `alloc` takes a number of MiB up to {MAX_ALLOC_MIB}");
                2
            }
        },
        (Some("fork"), [n]) => match n.to_str().and_then(|t| t.parse::<usize>().ok()) {
            Some(n) if n <= MAX_FORK => fork(n),
            _ => {
                eprintln!("openseat-shim: `fork` takes a number up to {MAX_FORK}");
                2
            }
        },
        (Some("cpu"), []) => cpu(),
        (Some("connect"), targets) => each("connect", targets, |t| {
            std::os::unix::net::UnixStream::connect(t).map(|_| String::new())
        }),
        (Some("net"), targets) => each("net", targets, net),
        (Some("links"), []) => links(),
        (Some("userns"), []) => userns(),
        (Some("limits"), []) => limits(),
        (Some("sleep"), [s]) => match s.to_str().and_then(|t| t.parse::<u64>().ok()) {
            Some(s) if s <= MAX_SLEEP => {
                let answered = print("sleep", &format!(",\"seconds\":{s}"));
                std::thread::sleep(Duration::from_secs(s));
                answered
            }
            _ => {
                eprintln!("openseat-shim: `sleep` takes a number of seconds up to {MAX_SLEEP}");
                2
            }
        },
        (Some("labels"), sockets) => labels(sockets),
        // Held by `fork`: waits until its standard input closes.
        (Some("hold"), []) => {
            let _ = std::io::stdin().read(&mut [0u8; 1]);
            0
        }
        _ => {
            eprintln!("openseat-shim: the probe is not understood; {USAGE}");
            2
        }
    }
}

fn ids(dir: &str) -> u8 {
    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    let owner = open_without_links(dir, OFlags::RDONLY | OFlags::DIRECTORY)
        .and_then(|fd| Ok(rustix::fs::fstat(fd.as_fd())?));
    let dir_part = match owner {
        Ok(stat) => format!(
            ",\"dir_uid\":{},\"dir_gid\":{},\"dir_mode\":{}",
            stat.st_uid,
            stat.st_gid,
            json::string(&format!("{:04o}", stat.st_mode & 0o7777))
        ),
        Err(e) => format!(
            ",\"dir_errno\":{},\"dir_error\":{}{}",
            e.raw_os_error()
                .map_or("null".to_owned(), |n| n.to_string()),
            json::string(&e.to_string()),
            if e.raw_os_error() == Some(Errno::LOOP.raw_os_error()) {
                ",\"dir_refused\":\"link\""
            } else {
                ""
            }
        ),
    };
    print(
        "ids",
        &format!(
            ",\"uid\":{uid},\"gid\":{gid},\"dir\":{}{dir_part}",
            json::string(dir)
        ),
    )
}

/// Opens `path` with `flags` without following a link in any of its
/// components: `openat2` with `RESOLVE_NO_SYMLINKS` (which also refuses
/// the magic links of `/proc`). A link anywhere in the path is `ELOOP`.
/// On a kernel without `openat2` (before Linux 5.6), the same is done one
/// component at a time ([`open_component_wise`]).
fn open_without_links(path: &str, flags: OFlags) -> std::io::Result<OwnedFd> {
    // `RESOLVE_NO_SYMLINKS` covers the last component too; `O_NOFOLLOW`
    // there would make a link a directory is asked for `ENOTDIR`.
    match rustix::fs::openat2(
        rustix::fs::CWD,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Err(Errno::NOSYS) => open_component_wise(path, flags | OFlags::NOFOLLOW | OFlags::CLOEXEC),
        opened => Ok(opened?),
    }
}

/// [`open_without_links`] without `openat2`: every directory of the path
/// is opened from the one before with `O_PATH | O_NOFOLLOW` and must be a
/// directory, not a link; the last component is looked at the same way
/// and then opened with `flags` relative to its directory, and must be
/// the same file.
fn open_component_wise(path: &str, flags: OFlags) -> std::io::Result<OwnedFd> {
    let look = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let start = if path.starts_with('/') { "/" } else { "." };
    let mut dir = rustix::fs::open(start, look | OFlags::DIRECTORY, Mode::empty())?;
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let Some((last, dirs)) = parts.split_last() else {
        return Ok(rustix::fs::openat(&dir, ".", flags, Mode::empty())?);
    };
    for part in dirs {
        let next = rustix::fs::openat(&dir, *part, look, Mode::empty())?;
        match FileType::from_raw_mode(rustix::fs::fstat(&next)?.st_mode) {
            FileType::Directory => dir = next,
            FileType::Symlink => return Err(Errno::LOOP.into()),
            _ => return Err(Errno::NOTDIR.into()),
        }
    }
    let seen = rustix::fs::fstat(rustix::fs::openat(&dir, *last, look, Mode::empty())?)?;
    if FileType::from_raw_mode(seen.st_mode) == FileType::Symlink {
        return Err(Errno::LOOP.into());
    }
    let opened = rustix::fs::openat(&dir, *last, flags, Mode::empty())?;
    let now = rustix::fs::fstat(&opened)?;
    if (now.st_dev, now.st_ino) != (seen.st_dev, seen.st_ino) {
        // Swapped between the look and the open: a link put in its place.
        return Err(Errno::LOOP.into());
    }
    Ok(opened)
}

fn open(path: &str) -> std::io::Result<String> {
    let fd = open_without_links(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY)?;
    let stat = rustix::fs::fstat(&fd)?;
    Ok(format!(",\"kind\":{}", json::string(kind(stat.st_mode))))
}

/// 128 random bits from the kernel, as hexadecimal digits.
fn random_hex() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        let rest = bytes.get_mut(filled..).unwrap_or(&mut []);
        match rustix::rand::getrandom(rest, rustix::rand::GetRandomFlags::empty()) {
            Ok(n) => filled += n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn write(dir: &str) -> std::io::Result<String> {
    let dir = open_without_links(dir, OFlags::RDONLY | OFlags::DIRECTORY)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    loop {
        let name = format!(".openseat-probe-{}", random_hex()?);
        match rustix::fs::openat(&dir, name.as_str(), flags, Mode::from_bits_truncate(0o600)) {
            Ok(_) => {
                let _ = rustix::fs::unlinkat(&dir, name.as_str(), rustix::fs::AtFlags::empty());
                return Ok(String::new());
            }
            // Taken: content cannot guess the next one.
            Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn alloc(mib: usize) -> u8 {
    let mut held: Vec<Vec<u8>> = Vec::new();
    let mut reached = 0usize;
    for _ in 0..mib {
        let mut chunk = Vec::new();
        if chunk.try_reserve_exact(1024 * 1024).is_err() {
            break;
        }
        // Touched, so that the memory is really taken.
        chunk.resize(1024 * 1024, 1u8);
        held.push(chunk);
        reached += 1;
    }
    print(
        "alloc",
        &format!(",\"asked_mib\":{mib},\"reached_mib\":{reached}"),
    )
}

fn fork(n: usize) -> u8 {
    let me = match std::env::current_exe() {
        Ok(me) => me,
        Err(e) => {
            return print(
                "fork",
                &format!(
                    ",\"asked\":{n},\"started\":0,\"error\":{}",
                    json::string(&e.to_string())
                ),
            );
        }
    };
    let mut children = Vec::new();
    let mut error = None;
    for _ in 0..n {
        match Command::new(&me)
            .args(["probe", "hold"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => children.push(child),
            Err(e) => {
                error = Some(e.to_string());
                break;
            }
        }
    }
    let started = children.len();
    for child in &mut children {
        drop(child.stdin.take());
    }
    for mut child in children {
        let _ = child.wait();
    }
    let error = error.map_or(String::new(), |e| {
        format!(",\"error\":{}", json::string(&e))
    });
    print(
        "fork",
        &format!(",\"asked\":{n},\"started\":{started}{error}"),
    )
}

fn cgroup_file(name: &str) -> Result<String, String> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup").map_err(|e| e.to_string())?;
    let path = cgroups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or("no cgroup v2")?;
    if !path.starts_with('/') || path.split('/').any(|p| p == "..") {
        return Err("the cgroup's path is not plain".to_owned());
    }
    let file = format!("/sys/fs/cgroup{}/{name}", path.trim_end_matches('/'));
    let mut text = String::new();
    std::fs::File::open(file)
        .and_then(|f| f.take(4096).read_to_string(&mut text))
        .map_err(|e| e.to_string())?;
    Ok(text.trim().to_owned())
}

fn cpu() -> u8 {
    match cgroup_file("cpu.max") {
        Ok(max) => print("cpu", &format!(",\"cpu_max\":{}", json::string(&max))),
        Err(e) => print("cpu", &format!(",\"error\":{}", json::string(&e))),
    }
}

fn net(target: &str) -> std::io::Result<String> {
    let address: std::net::SocketAddr = target.parse().map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "not an address and port")
    })?;
    // A connection that times out is named by its error number: through
    // pasta a refusal of the host's filter reaches the container as no
    // answer at all (4.3-F, first real runs).
    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(3))
        .map(|_| String::new())
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut && e.raw_os_error().is_none() {
                Errno::TIMEDOUT.into()
            } else {
                e
            }
        })
}

/// `unshare(0)`, which only a filter that refuses `unshare` whatever its
/// flags refuses, then `unshare(CLONE_NEWUSER)`, which must fail with
/// `EPERM` in every container of the kind.
fn userns() -> u8 {
    #[allow(deprecated)]
    let attempt = |flags| {
        rustix::thread::unshare(flags)
            .map(|()| String::new())
            .map_err(std::io::Error::from)
    };
    let none = result("unshare(0)", attempt(rustix::thread::UnshareFlags::empty()));
    let user = result(
        "unshare(CLONE_NEWUSER)",
        attempt(rustix::thread::UnshareFlags::NEWUSER),
    );
    print("userns", &format!(",\"results\":[{none},{user}]"))
}

/// The limits of open files and of processes, from `/proc/self/limits`:
/// what the runtime's service let the container have.
fn limits() -> u8 {
    match std::fs::read_to_string("/proc/self/limits") {
        Ok(text) => {
            let field = |name: &str| -> String {
                text.lines()
                    .find(|l| l.starts_with(name))
                    .map(|l| {
                        let parts: Vec<&str> = l[name.len()..].split_whitespace().collect();
                        let n = |s: Option<&&str>| match s {
                            Some(&"unlimited") => "null".to_owned(),
                            Some(v) if v.bytes().all(|b| b.is_ascii_digit()) => (*v).to_owned(),
                            _ => "null".to_owned(),
                        };
                        format!(
                            "{{\"soft\":{},\"hard\":{}}}",
                            n(parts.first()),
                            n(parts.get(1))
                        )
                    })
                    .unwrap_or_else(|| "null".to_owned())
            };
            print(
                "limits",
                &format!(
                    ",\"open_files\":{},\"processes\":{}",
                    field("Max open files"),
                    field("Max processes")
                ),
            )
        }
        Err(e) => print(
            "limits",
            &format!(",\"error\":{}", json::string(&e.to_string())),
        ),
    }
}

/// The container's labels from inside: `/run/.containerenv` read (it
/// must not hold the text `openseat.`: a label of the Hub's read from
/// inside is `ok`; a file without one is refused with `ENODATA`), then
/// each socket of the runtime's API connected to.
fn labels(sockets: &[OsString]) -> u8 {
    let mut results = vec![result(CONTAINERENV, {
        match open_without_links(CONTAINERENV, OFlags::RDONLY | OFlags::NONBLOCK) {
            Ok(fd) => {
                let mut text = String::new();
                match std::fs::File::from(fd)
                    .take(1 << 20)
                    .read_to_string(&mut text)
                {
                    Ok(_) if text.contains("openseat.") => Ok(String::new()),
                    Ok(_) => Err(std::io::Error::from_raw_os_error(
                        Errno::NODATA.raw_os_error(),
                    )),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    })];
    for socket in sockets {
        let socket = socket.to_string_lossy();
        results.push(result(
            &socket,
            std::os::unix::net::UnixStream::connect(socket.as_ref()).map(|_| String::new()),
        ));
    }
    print("labels", &format!(",\"results\":[{}]", results.join(",")))
}

fn links() -> u8 {
    match std::fs::read_dir("/sys/class/net") {
        Ok(dir) => {
            let mut names: Vec<String> = dir
                .filter_map(Result::ok)
                .map(|e| json::string(&e.file_name().to_string_lossy()))
                .collect();
            names.sort();
            print("links", &format!(",\"links\":[{}]", names.join(",")))
        }
        Err(e) => print(
            "links",
            &format!(",\"error\":{}", json::string(&e.to_string())),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both ways of resolving give the same answers: `openat2`, and one
    /// component at a time, as on a kernel without it.
    #[test]
    fn no_link_is_followed_in_any_component_either_way() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("l")).unwrap();
        std::os::unix::fs::symlink("f", root.join("a/b/lf")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            root.join("a/fifo"),
            FileType::Fifo,
            Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        let path = |p: &str| root.join(p).display().to_string();
        let file = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY;
        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY;
        let ways: [fn(&str, OFlags) -> std::io::Result<OwnedFd>; 2] =
            [open_without_links, |p, f| {
                open_component_wise(p, f | OFlags::NOFOLLOW | OFlags::CLOEXEC)
            }];
        let errno = |r: std::io::Result<OwnedFd>| r.err().and_then(|e| e.raw_os_error());
        for (n, way) in ways.into_iter().enumerate() {
            assert!(way(&path("a/b/f"), file).is_ok(), "way {n}");
            assert!(way(&path("a/b"), dir_flags).is_ok(), "way {n}");
            assert!(way(&path("a/b/../b/f"), file).is_ok(), "way {n}");
            assert!(way("/", dir_flags).is_ok(), "way {n}");
            // A pipe opens without blocking.
            assert!(way(&path("a/fifo"), file).is_ok(), "way {n}");
            let eloop = Some(Errno::LOOP.raw_os_error());
            assert_eq!(errno(way(&path("l/b/f"), file)), eloop, "way {n}");
            assert_eq!(errno(way(&path("l/b"), dir_flags)), eloop, "way {n}");
            assert_eq!(errno(way(&path("l"), dir_flags)), eloop, "way {n}");
            assert_eq!(errno(way(&path("a/b/lf"), file)), eloop, "way {n}");
            assert_eq!(
                errno(way(&path("a/b/f/x"), file)),
                Some(Errno::NOTDIR.raw_os_error()),
                "way {n}"
            );
        }
    }
}
