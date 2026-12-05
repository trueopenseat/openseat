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
//! ```
//!
//! Each prints one JSON object on standard output and ends with 0; an
//! attempt that is refused is a result, not a failure. Arguments it does
//! not understand end it with 2. Each attempt says what the kernel
//! answered, not what that means: `ok`, and on failure `errno` (the
//! number) and `errno_name` (such as `EROFS`), beside the message. Nothing
//! is followed: `open` uses `O_NOFOLLOW | O_NONBLOCK`, so a link or a pipe
//! is a result. `write` makes its own file, `.openseat-probe-<32 hex
//! digits>`, with `O_CREAT | O_EXCL | O_NOFOLLOW` in a directory opened
//! with `O_DIRECTORY | O_NOFOLLOW`, and removes it through that directory:
//! nothing the image put at a name can stand in for the answer, and only
//! `EROFS` from the kernel means a read-only file system.
//!
//! Which answers come from the kernel alone, and which the image or a
//! process in the container could shape, is listed in
//! `docs/platforms.md` ("The shim").

use crate::json;
use rustix::fs::{FileType, Mode, OFlags};
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::AsFd;
use std::process::{Command, Stdio};
use std::time::Duration;

const USAGE: &str = "`probe` takes `ids <dir>`, `open <path>...`, `write <dir>...`, \
    `alloc <MiB>`, `fork <n>`, `cpu`, `connect <socket>...`, `net <addr:port>...` or `links`";

/// The most memory `alloc` takes: 64 GiB.
const MAX_ALLOC_MIB: usize = 64 * 1024;
/// The most processes `fork` starts.
const MAX_FORK: usize = 4096;

/// The fields of a failure: the error number and its name when the kernel
/// gave one, and the message.
fn error_fields(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => format!(
            ",\"errno\":{n},\"errno_name\":{},\"error\":{}",
            json::string(&format!("{:?}", nix::errno::Errno::from_raw(n))),
            json::string(&e.to_string())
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
    println!("{{\"probe\":{}{fields}}}", json::string(mode));
    0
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
    let owner = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .and_then(|fd| rustix::fs::fstat(fd.as_fd()));
    let dir_part = match owner {
        Ok(stat) => format!(
            ",\"dir_uid\":{},\"dir_gid\":{},\"dir_mode\":{}",
            stat.st_uid,
            stat.st_gid,
            json::string(&format!("{:04o}", stat.st_mode & 0o7777))
        ),
        Err(e) => format!(
            ",\"dir_errno\":{},\"dir_error\":{}",
            e.raw_os_error(),
            json::string(&e.to_string())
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

fn open(path: &str) -> std::io::Result<String> {
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty())?;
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
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn write(dir: &str) -> std::io::Result<String> {
    let dir = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    loop {
        let name = format!(".openseat-probe-{}", random_hex()?);
        match rustix::fs::openat(&dir, name.as_str(), flags, Mode::from_bits_truncate(0o600)) {
            Ok(_) => {
                let _ = rustix::fs::unlinkat(&dir, name.as_str(), rustix::fs::AtFlags::empty());
                return Ok(String::new());
            }
            // Taken: content cannot guess the next one.
            Err(rustix::io::Errno::EXIST) => {}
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
    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(3)).map(|_| String::new())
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
