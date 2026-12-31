//! The program as the Hub starts it: a plan, a project, the proxy of the
//! build and a repository. Nothing here leaves the machine.
#![cfg(unix)]

mod stand_in;

use openseat_mix::{FETCH_PLAN, FetchPlan, GitPackage, HexPackage, RELEASE_SCRIPT};
use stand_in::{Package, Repository, gzip, header, hex_archive, sha256, tarball};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

/// The build's proxy: `CONNECT` to the named hosts only. Every host is
/// this machine.
struct Proxy {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Proxy {
    fn start(allowed: &[&str]) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let allowed: Vec<String> = allowed.iter().map(|h| (*h).to_owned()).collect();
        let log = seen.clone();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let (allowed, log) = (allowed.clone(), log.clone());
                std::thread::spawn(move || tunnel(client, &allowed, &log));
            }
        });
        Proxy { port, seen }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn tunnel(mut client: TcpStream, allowed: &[String], log: &Mutex<Vec<String>>) {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if client.read_exact(&mut byte).is_err() {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let target = head
        .strip_prefix("CONNECT ")
        .and_then(|rest| rest.split(' ').next())
        .and_then(|target| target.rsplit_once(':'));
    let Some((host, port)) = target else {
        let _ = client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n");
        return;
    };
    log.lock().unwrap().push(host.to_owned());
    if !allowed.iter().any(|a| a == host) {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let Ok(mut server) = TcpStream::connect(("127.0.0.1", port.parse().unwrap())) else {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
        return;
    };
    let _ = client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
    let (mut up_from, mut up_to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut up_from, &mut up_to);
        let _ = up_to.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut server, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Write);
}

/// A build's scratch directory.
struct Build {
    dir: tempfile::TempDir,
}

impl Build {
    fn new() -> Build {
        let dir = tempfile::tempdir().unwrap();
        for name in ["project", "home", "tmp"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        Build { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn deps(&self) -> PathBuf {
        self.path("project/deps")
    }

    fn command(&self, plan: &FetchPlan, repository: &Repository, proxy: &Proxy) -> Command {
        std::fs::write(self.path(FETCH_PLAN), serde_json::to_vec(plan).unwrap()).unwrap();
        let mut command = program();
        command
            .arg("fetch")
            .arg(self.path(FETCH_PLAN))
            .arg(self.path("project"))
            .env("HOME", self.path("home"))
            .env("TMPDIR", self.path("tmp"))
            .env("SSL_CERT_FILE", repository.ca_file())
            .env("https_proxy", format!("http://127.0.0.1:{}", proxy.port))
            // As a build has them; nothing may bypass the proxy.
            .env("NO_PROXY", "localhost")
            .env("no_proxy", "localhost");
        command
    }

    fn fetch(&self, plan: &FetchPlan, repository: &Repository, proxy: &Proxy) -> Output {
        self.command(plan, repository, proxy).output().unwrap()
    }

    /// Whether `deps/` holds nothing, or is not there.
    fn has_no_deps(&self) -> bool {
        std::fs::read_dir(self.deps()).map_or(true, |mut d| d.next().is_none())
    }
}

fn program() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_openseat-mix"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
}

fn hex(app: &str, name: &str, version: &str, sha256: String) -> HexPackage {
    HexPackage {
        app: app.into(),
        name: name.into(),
        version: version.into(),
        sha256,
    }
}

fn plan(repository: &Repository, hex: Vec<HexPackage>) -> FetchPlan {
    FetchPlan {
        repository: repository.url(),
        hex,
        git: Vec::new(),
    }
}

/// The one line on standard error, after its code.
#[track_caller]
fn refused(output: &Output, code: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let line = stderr
        .strip_prefix(&format!("openseat-mix: {code}: "))
        .unwrap_or_else(|| panic!("not {code}: {stderr}"));
    assert_eq!(line.matches('\n').count(), 1, "{stderr}");
    line.trim_end().to_owned()
}

#[track_caller]
fn done(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn foo() -> Package {
    Package::new("foo_ex", "1.0.0")
        .file("mix.exs", "raise \"never evaluated\"\n")
        .file("lib/deep/foo.ex", "defmodule Foo do\nend\n")
}

#[test]
fn packages_are_fetched_checked_and_unpacked() {
    let bar = Package::new("bar", "0.2.0-rc.1").file("mix.exs", "bar");
    let repository = Repository::start(&[foo(), bar.clone()]);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    let plan = plan(
        &repository,
        vec![
            hex("foo", "foo_ex", "1.0.0", foo().sha256()),
            hex("bar", "bar", "0.2.0-rc.1", bar.sha256()),
        ],
    );
    let output = build.fetch(&plan, &repository, &proxy);
    done(&output);
    let read = |path: &str| std::fs::read_to_string(build.deps().join(path)).unwrap();
    assert_eq!(read("foo/mix.exs"), "raise \"never evaluated\"\n");
    assert_eq!(read("foo/lib/deep/foo.ex"), "defmodule Foo do\nend\n");
    assert!(read("foo/hex_metadata.config").contains("<<\"foo_ex\">>"));
    assert_eq!(read("bar/mix.exs"), "bar");
    assert!(!build.deps().join("foo_ex").exists());
    assert_eq!(proxy.seen(), ["localhost", "localhost"]);
    assert_eq!(std::fs::read_dir(build.path("tmp")).unwrap().count(), 0);
    let log = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(log.contains("2 packages checked"), "{log}");
}

#[test]
fn more_packages_than_downloads_at_a_time_all_arrive() {
    let packages: Vec<Package> = (0..30)
        .map(|n| Package::new(&format!("p{n}"), "1.0.0").file("mix.exs", &format!("{n}")))
        .collect();
    let repository = Repository::start(&packages);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    let list = packages
        .iter()
        .map(|p| hex(&p.name, &p.name, "1.0.0", p.sha256()))
        .collect();
    done(&build.fetch(&plan(&repository, list), &repository, &proxy));
    for n in 0..30 {
        let text = std::fs::read_to_string(build.deps().join(format!("p{n}/mix.exs"))).unwrap();
        assert_eq!(text, n.to_string());
    }
}

#[test]
fn an_archive_with_another_checksum_is_never_opened() {
    let repository = Repository::start(&[foo()]);
    // Were it opened, the message would say that this is no archive.
    repository.serve(&tarball("foo_ex", "1.0.0"), b"not an archive".to_vec());
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    let plan = plan(
        &repository,
        vec![hex("foo", "foo_ex", "1.0.0", foo().sha256())],
    );
    let why = refused(
        &build.fetch(&plan, &repository, &proxy),
        "restore.package_build_failed",
    );
    assert!(
        why.contains("`foo_ex` 1.0.0") && why.contains("checksum"),
        "{why}"
    );
    assert!(build.has_no_deps());
    // The answer was whole, so it is not asked for again.
    assert_eq!(repository.requests().len(), 1);
}

/// Fetches one package `bad` whose archive is `archive`.
#[track_caller]
fn refuse_archive(archive: Vec<u8>) -> String {
    let repository = Repository::start(&[]);
    let sum = sha256(&archive);
    repository.serve(&tarball("bad", "1.0.0"), archive);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    std::fs::write(build.path("project/mix.exs"), "untouched").unwrap();
    let before = tree(build.dir.path());
    let output = build.fetch(
        &plan(&repository, vec![hex("bad", "bad", "1.0.0", sum)]),
        &repository,
        &proxy,
    );
    let why = refused(&output, "restore.package_build_failed");
    assert!(why.contains("`bad` 1.0.0"), "{why}");
    assert!(build.has_no_deps(), "{why}");
    let mut after = tree(build.dir.path());
    after.retain(|p| !p.ends_with("fetch.json") && !p.ends_with("deps"));
    assert_eq!(before, after, "{why}");
    why
}

fn tree(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        found.push(entry.path());
        if entry.file_type().unwrap().is_dir() {
            found.extend(tree(&entry.path()));
        }
    }
    found.sort();
    found
}

/// A `contents.tar.gz` of one entry whose name is written as it is.
fn entry(path: &str, kind: tar::EntryType, link: &str, text: &[u8]) -> Vec<u8> {
    let mut header = header(text.len() as u64, kind);
    let raw = header.as_ustar_mut().unwrap();
    raw.name[..path.len()].copy_from_slice(path.as_bytes());
    raw.linkname[..link.len()].copy_from_slice(link.as_bytes());
    header.set_cksum();
    let mut out = header.as_bytes().to_vec();
    out.extend_from_slice(text);
    out.resize(out.len().next_multiple_of(512), 0);
    out
}

#[test]
fn an_archive_that_leaves_its_directory_is_refused() {
    use tar::EntryType as Kind;
    let file = |path: &str| entry(path, Kind::Regular, "", b"x");
    let two = |a: Vec<u8>, b: Vec<u8>| [a, b].concat();
    for (what, contents, expected) in [
        ("above", file("../x"), "`../x`"),
        ("above, later", file("lib/../../x"), "`lib/../../x`"),
        ("absolute", file("/x"), "`/x`"),
        ("a link", entry("l", Kind::Symlink, "/etc", b""), "`l`"),
        (
            "a file through a link",
            two(entry("l", Kind::Symlink, "..", b""), file("l/x")),
            "`l`",
        ),
        (
            "a hard link",
            entry("h", Kind::Link, "/etc/passwd", b""),
            "`h`",
        ),
        ("a device", entry("c", Kind::Char, "", b""), "`c`"),
        ("a block device", entry("b", Kind::Block, "", b""), "`b`"),
        ("a FIFO", entry("f", Kind::Fifo, "", b""), "`f`"),
        ("twice", two(file("a"), file("a")), "`a` twice"),
        (
            "twice, written otherwise",
            two(file("a"), file("./a")),
            "`./a` twice",
        ),
        (
            "a file as a directory",
            two(file("a"), file("a/b")),
            "`a/b`",
        ),
        ("a line break", file("a\nb"), "`a\\nb`"),
        ("no name", file("./"), "`./`"),
    ] {
        let why = refuse_archive(hex_archive("bad", "1.0.0", &gzip(&contents)));
        assert!(why.contains(expected), "{what}: {why}");
    }
    // The name may also come from an extended header.
    let long = format!("../{}", "x".repeat(200));
    let mut contents = tar::Builder::new(Vec::new());
    contents
        .append_pax_extensions([("path", long.as_bytes())])
        .unwrap();
    let mut contents = contents.into_inner().unwrap();
    contents.truncate(contents.len() - 1024);
    contents.extend(file("harmless"));
    let why = refuse_archive(hex_archive("bad", "1.0.0", &gzip(&contents)));
    assert!(why.contains("`../xxx"), "{why}");
}

#[test]
fn an_archive_that_hex_did_not_make_is_refused() {
    let why = refuse_archive(b"no archive at all".to_vec());
    assert!(why.contains("cannot be read"), "{why}");
    let why = refuse_archive(entry("contents.tar.gz", tar::EntryType::Regular, "", b""));
    assert!(why.contains("cannot be read"), "{why}");
    let whole = hex_archive("bad", "1.0.0", &gzip(&[0; 1024]));
    // Another member beside Hex's four; the same member twice.
    for name in ["extra", "VERSION"] {
        let mut more = entry(name, tar::EntryType::Regular, "", b"3");
        more.extend_from_slice(&whole);
        let why = refuse_archive(more);
        assert!(why.contains(&format!("`{name}`")), "{why}");
    }
    // Cut off inside a file.
    let mut half = entry("lib/a.ex", tar::EntryType::Regular, "", &[b'x'; 5000]);
    half.truncate(2000);
    let why = refuse_archive(hex_archive("bad", "1.0.0", &gzip(&half)));
    assert!(why.contains("cannot be read"), "{why}");
}

/// Zeros in a `.tar.gz`: small packed, large unpacked.
fn zeros(entries: &[u64]) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let block = vec![0u8; 1 << 20];
    for (n, size) in entries.iter().enumerate() {
        let mut header = header(*size, tar::EntryType::Regular);
        header.set_path(format!("f{n}")).unwrap();
        header.set_cksum();
        out.write_all(header.as_bytes()).unwrap();
        let mut left = size.next_multiple_of(512) as usize;
        while left > 0 {
            let part = left.min(block.len());
            out.write_all(&block[..part]).unwrap();
            left -= part;
        }
    }
    out.finish().unwrap()
}

#[test]
fn an_archive_that_is_too_large_is_refused() {
    const MIB: u64 = 1 << 20;
    let why = refuse_archive(vec![0; (64 * MIB + 1) as usize]);
    assert!(why.contains("64 MiB"), "{why}");
    let unpacked = zeros(&[300 * MIB, 212 * MIB + 1]);
    let why = refuse_archive(hex_archive("bad", "1.0.0", &unpacked));
    assert!(why.contains("512 MiB"), "{why}");
    let why = refuse_archive(hex_archive("bad", "1.0.0", &zeros(&vec![0; 100_001])));
    assert!(why.contains("100000"), "{why}");
    // A name of 100 MiB would be read into memory.
    let mut head = tar::Header::new_gnu();
    head.set_path("././@LongLink").unwrap();
    head.set_entry_type(tar::EntryType::GNULongName);
    head.set_size(100 * MIB);
    head.set_cksum();
    let mut long = head.as_bytes().to_vec();
    long.resize(long.len() + 100 * MIB as usize, b'x');
    let why = refuse_archive(hex_archive("bad", "1.0.0", &gzip(&long)));
    assert!(why.contains("too long"), "{why}");
}

/// Directories that no entry names cost disk too.
#[test]
fn an_archive_with_too_deep_a_path_is_refused() {
    let archive = |parts: usize| {
        let mut contents = tar::Builder::new(Vec::new());
        let mut header = header(0, tar::EntryType::Regular);
        contents
            .append_data(&mut header, vec!["d"; parts].join("/"), &[][..])
            .unwrap();
        hex_archive("bad", "1.0.0", &gzip(&contents.into_inner().unwrap()))
    };
    let why = refuse_archive(archive(65));
    assert!(why.contains("64 parts"), "{why}");

    let repository = Repository::start(&[]);
    repository.serve(&tarball("bad", "1.0.0"), archive(64));
    let proxy = Proxy::start(&["localhost"]);
    let list = vec![hex("bad", "bad", "1.0.0", sha256(&archive(64)))];
    done(&Build::new().fetch(&plan(&repository, list), &repository, &proxy));
}

/// Every name in a message is a stranger's, and may be a MiB of control
/// characters, each of which is written out as several.
#[test]
fn a_message_is_short_whatever_name_it_repeats() {
    let long = |kind: tar::EntryType| {
        let mut contents = tar::Builder::new(Vec::new());
        contents
            .append_pax_extensions([("path", vec![1; 1_000_000].as_slice())])
            .unwrap();
        let mut contents = contents.into_inner().unwrap();
        contents.truncate(contents.len() - 1024);
        contents.extend(entry("a", kind, "", b""));
        contents
    };
    for archive in [
        long(tar::EntryType::Regular),
        hex_archive("bad", "1.0.0", &gzip(&long(tar::EntryType::Regular))),
        hex_archive("bad", "1.0.0", &gzip(&long(tar::EntryType::Symlink))),
    ] {
        let why = refuse_archive(archive);
        assert!(why.contains("\\u{1}") && why.len() < 600, "{}", why.len());
    }

    let repository = Repository::start(&[]);
    let proxy = Proxy::start(&["localhost"]);
    let app = "\u{1}".repeat(1_000_000);
    let list = vec![hex(&app, "a", "1.0.0", "0".repeat(64))];
    let output = Build::new().fetch(&plan(&repository, list), &repository, &proxy);
    let why = refused(&output, "restore.unsupported_source");
    assert!(why.len() < 600, "{}", why.len());
    // A fault whose text comes from elsewhere is cut as a whole.
    let build = Build::new();
    let text = format!("{{\"{}\":1}}", "x".repeat(1_000_000));
    std::fs::write(build.path(FETCH_PLAN), text).unwrap();
    let output = program()
        .arg("fetch")
        .arg(build.path(FETCH_PLAN))
        .arg(build.path("project"))
        .output()
        .unwrap();
    refused(&output, "restore.package_build_failed");
    assert!(output.stderr.len() <= 8192, "{}", output.stderr.len());
}

/// A plan of a package that is refused, once the other one was asked for,
/// and of that other one.
fn beside(repository: &Repository, other: &str) -> FetchPlan {
    repository.refuse_after(&tarball("foo_ex", "1.0.0"), 404, other);
    let mut plan = git_plan(repository, &"a".repeat(40), None);
    plan.hex.push(hex("foo", "foo_ex", "1.0.0", "0".repeat(64)));
    if other.starts_with("/tarballs/") {
        plan.git.clear();
        plan.hex.push(hex("slow", "slow", "1.0.0", "0".repeat(64)));
    }
    plan
}

#[test]
fn a_server_that_stalls_or_trickles_does_not_hold_back_a_failure() {
    for other in ["/git/icons.git/info/refs", "/tarballs/slow-1.0.0.tar"] {
        for stall in [true, false] {
            let repository = Repository::start(&[]);
            if stall {
                repository.stall(other);
            } else {
                repository.trickle(other);
            }
            let proxy = Proxy::start(&["localhost"]);
            let build = Build::new();
            let started = std::time::Instant::now();
            let output = build.fetch(&beside(&repository, other), &repository, &proxy);
            let took = started.elapsed();
            let why = refused(&output, "restore.package_build_failed");
            assert!(why.contains("404"), "{why}");
            assert!(took.as_secs() < 20, "{other}: {took:?}");
            assert!(build.has_no_deps());
        }
    }
}

/// The Hub cancels a build on `process` by killing this program's process
/// group; `git` has one of its own.
#[test]
fn git_ends_with_the_program() {
    let other = "/git/icons.git/info/refs";
    let repository = Repository::start(&[]);
    repository.stall(other);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    let plan = git_plan(&repository, &"a".repeat(40), None);
    let mut child = build
        .command(&plan, &repository, &proxy)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let until = |what: &str, met: &dyn Fn() -> bool| {
        let started = std::time::Instant::now();
        while !met() {
            assert!(started.elapsed().as_secs() < 20, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    until("git asks", &|| !repository.requests().is_empty());
    assert_eq!(repository.gone(), 0);
    child.kill().unwrap();
    child.wait().unwrap();
    until("git ends", &|| repository.gone() == 1);
}

#[test]
fn a_missing_git_is_named() {
    let repository = Repository::start(&[]);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    let output = build
        .command(
            &git_plan(&repository, &"a".repeat(40), None),
            &repository,
            &proxy,
        )
        .env("PATH", build.path("tmp"))
        .output()
        .unwrap();
    let why = refused(&output, "restore.package_build_failed");
    assert!(why.contains("The operator installs it"), "{why}");
}

#[test]
fn a_redirect_to_another_host_goes_through_the_proxy() {
    let repository = Repository::start(&[]);
    let path = tarball("foo_ex", "1.0.0");
    repository.serve("/store/foo.tar", foo().archive());
    let plan = plan(
        &repository,
        vec![hex("foo", "foo_ex", "1.0.0", foo().sha256())],
    );

    repository.redirect(
        &path,
        &format!(
            "{}/store/foo.tar?signed=1",
            repository.url_at("files.localhost")
        ),
    );
    let proxy = Proxy::start(&["localhost", "files.localhost"]);
    let build = Build::new();
    done(&build.fetch(&plan, &repository, &proxy));
    assert!(build.deps().join("foo/mix.exs").is_file());
    assert_eq!(proxy.seen(), ["localhost", "files.localhost"]);

    repository.redirect(
        &path,
        &format!("{}/store/foo.tar", repository.url_at("denied.localhost")),
    );
    let build = Build::new();
    let why = refused(
        &build.fetch(&plan, &repository, &proxy),
        "restore.repository_denied",
    );
    assert!(why.contains("`denied.localhost`"), "{why}");
    assert!(build.has_no_deps());

    // Never to an address without TLS, and not for ever.
    repository.redirect(&path, "http://files.localhost/store/foo.tar");
    refused(
        &Build::new().fetch(&plan, &repository, &proxy),
        "restore.package_build_failed",
    );
    repository.redirect(&path, &path);
    refused(
        &Build::new().fetch(&plan, &repository, &proxy),
        "restore.package_build_failed",
    );
}

#[test]
fn a_broken_download_is_tried_three_times() {
    let repository = Repository::start(&[foo()]);
    let proxy = Proxy::start(&["localhost"]);
    let plan = plan(
        &repository,
        vec![hex("foo", "foo_ex", "1.0.0", foo().sha256())],
    );
    repository.break_next(2);
    let build = Build::new();
    done(&build.fetch(&plan, &repository, &proxy));
    assert!(build.deps().join("foo/mix.exs").is_file());
    assert_eq!(repository.requests().len(), 3);

    repository.break_next(3);
    let build = Build::new();
    let why = refused(
        &build.fetch(&plan, &repository, &proxy),
        "restore.repository_unreachable",
    );
    assert!(why.contains("`foo_ex` 1.0.0"), "{why}");
    assert_eq!(repository.requests().len(), 6);
    assert!(build.has_no_deps());

    // An answer that says no is final.
    repository.refuse(&tarball("foo_ex", "1.0.0"), 404);
    let why = refused(
        &Build::new().fetch(&plan, &repository, &proxy),
        "restore.package_build_failed",
    );
    assert!(why.contains("404"), "{why}");
    assert_eq!(repository.requests().len(), 7);
}

#[test]
fn nothing_is_fetched_without_the_proxy_or_from_an_unknown_authority() {
    let repository = Repository::start(&[foo()]);
    let proxy = Proxy::start(&["localhost"]);
    let plan = plan(
        &repository,
        vec![hex("foo", "foo_ex", "1.0.0", foo().sha256())],
    );
    let build = Build::new();
    let output = build
        .command(&plan, &repository, &proxy)
        .env_remove("https_proxy")
        .output()
        .unwrap();
    refused(&output, "restore.repository_unreachable");
    // The certificate of another repository.
    let other = Repository::start(&[]);
    let output = Build::new()
        .command(&plan, &repository, &proxy)
        .env("SSL_CERT_FILE", other.ca_file())
        .output()
        .unwrap();
    let why = refused(&output, "restore.repository_unreachable");
    assert!(why.contains("certificate"), "{why}");
    assert_eq!(repository.requests(), Vec::<String>::new());
}

#[test]
fn a_name_that_is_no_plain_name_is_refused_before_anything_is_asked_for() {
    let repository = Repository::start(&[]);
    let proxy = Proxy::start(&["localhost"]);
    let sum = "0".repeat(64);
    let good = plan(&repository, vec![hex("a", "a", "1.0.0", sum.clone())]);
    let git = |url: &str, rev: &str, sparse: Option<&str>| GitPackage {
        app: "g".into(),
        url: url.into(),
        rev: rev.into(),
        sparse: sparse.map(str::to_owned),
    };
    let rev = "a".repeat(40);
    let url = "https://localhost/g.git";
    let with_hex = |app: &str, name: &str, version: &str, sum: &str| {
        let mut plan = good.clone();
        plan.hex.push(hex(app, name, version, sum.to_owned()));
        plan
    };
    let with_git = |package: GitPackage| {
        let mut plan = good.clone();
        plan.git.push(package);
        plan
    };
    let mut plans = vec![
        with_hex("../b", "b", "1.0.0", &sum),
        with_hex("", "b", "1.0.0", &sum),
        with_hex("b", "b/../c", "1.0.0", &sum),
        with_hex("b", "b", "1.0.0/../x", &sum),
        with_hex("b", "b", "1.0.0?x", &sum),
        with_hex("b", "b", "1.0.0", "ABC"),
        with_hex("a", "b", "1.0.0", &sum),
        with_git(git("--upload-pack=x", &rev, None)),
        with_git(git("http://localhost/g", &rev, None)),
        with_git(git("https://user:word@localhost/g", &rev, None)),
        with_git(git("https:///g", &rev, None)),
        with_git(git("https://localhost/g\n", &rev, None)),
        with_git(git(url, "main", None)),
        with_git(git(url, &rev[1..], None)),
        with_git(git(url, &rev, Some("../x"))),
        with_git(git(url, &rev, Some("/x"))),
        with_git(git(url, &rev, Some("-x"))),
        with_git(git(url, &rev, Some("a\nb"))),
        with_git(GitPackage {
            app: "a".into(),
            ..git(url, &rev, None)
        }),
    ];
    let mut elsewhere = good.clone();
    elsewhere.repository = "http://localhost".into();
    plans.push(elsewhere);
    for plan in plans {
        let build = Build::new();
        refused(
            &build.fetch(&plan, &repository, &proxy),
            "restore.unsupported_source",
        );
        assert!(!build.deps().exists());
    }
    assert_eq!(proxy.seen(), Vec::<String>::new());
}

#[test]
fn a_deps_directory_that_is_there_already_is_refused() {
    let repository = Repository::start(&[foo()]);
    let proxy = Proxy::start(&["localhost"]);
    let plan = plan(
        &repository,
        vec![hex("foo", "foo_ex", "1.0.0", foo().sha256())],
    );
    let build = Build::new();
    let outside = build.path("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, build.deps()).unwrap();
    refused(
        &build.fetch(&plan, &repository, &proxy),
        "restore.package_build_failed",
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

/// Runs the test's own `git` in `dir`.
#[track_caller]
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.test"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A repository `icons.git` with three commits. Returns the second, which
/// no branch or tag names.
fn icons(dir: &Path, format: &str) -> String {
    let work = dir.join("work");
    std::fs::create_dir_all(work.join("optimized/24")).unwrap();
    std::fs::create_dir_all(work.join("src/optimized")).unwrap();
    git(&work, &["init", "-q", &format!("--object-format={format}")]);
    let commit = |text: &str| {
        for path in ["optimized/24/a.svg", "src/optimized/b.svg", "package.json"] {
            std::fs::write(work.join(path), text).unwrap();
        }
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", text]);
        git(&work, &["rev-parse", "HEAD"])
    };
    commit("one");
    let second = commit("two");
    commit("three");
    git(dir, &["clone", "-q", "--bare", "work", "icons.git"]);
    second
}

fn git_plan(repository: &Repository, rev: &str, sparse: Option<&str>) -> FetchPlan {
    FetchPlan {
        repository: repository.url(),
        hex: Vec::new(),
        git: vec![GitPackage {
            app: "heroicons".into(),
            url: format!("{}/git/icons.git", repository.url()),
            rev: rev.into(),
            sparse: sparse.map(str::to_owned),
        }],
    }
}

#[test]
fn a_git_package_is_fetched_at_its_commit_and_keeps_its_git_directory() {
    let served = tempfile::tempdir().unwrap();
    let rev = icons(served.path(), "sha1");
    let repository = Repository::start(&[]);
    repository.serve_git(served.path(), true);
    let proxy = Proxy::start(&["localhost"]);

    for sparse in [None, Some("optimized")] {
        let build = Build::new();
        // Settings of the machine's user: a hook, a template with a hook,
        // and another address for every repository.
        let hooks = build.path("hooks");
        let template = build.path("template/hooks");
        let ran = build.path("a-hook-ran");
        for dir in [&hooks, &template] {
            std::fs::create_dir_all(dir).unwrap();
            for name in ["post-checkout", "reference-transaction"] {
                let hook = dir.join(name);
                std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", ran.display())).unwrap();
                std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let settings = format!(
            "[core]\n\thooksPath = {}\n[init]\n\ttemplateDir = {}\n\
             [url \"https://denied.localhost/\"]\n\tinsteadOf = https://localhost\n",
            hooks.display(),
            build.path("template").display()
        );
        std::fs::write(build.path("home/.gitconfig"), &settings).unwrap();
        let mut command = build.command(&git_plan(&repository, &rev, sparse), &repository, &proxy);
        command
            .env("GIT_CONFIG_SYSTEM", build.path("home/.gitconfig"))
            .env("GIT_TEMPLATE_DIR", build.path("template"))
            .env("GIT_DIR", build.path("elsewhere"))
            .env("GIT_SSL_NO_VERIFY", "1");
        done(&command.output().unwrap());

        let dep = build.deps().join("heroicons");
        assert_eq!(git(&dep, &["rev-parse", "HEAD"]), rev);
        assert_eq!(git(&dep, &["status", "--porcelain"]), "");
        // Mix compares it with the address of the lockfile.
        assert_eq!(
            git(&dep, &["config", "remote.origin.url"]),
            format!("{}/git/icons.git", repository.url())
        );
        assert_eq!(git(&dep, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(
            std::fs::read_to_string(dep.join("optimized/24/a.svg")).unwrap(),
            "two"
        );
        assert_eq!(dep.join("package.json").exists(), sparse.is_none());
        assert_eq!(dep.join("src/optimized/b.svg").exists(), sparse.is_none());
        assert!(!ran.exists());
        assert!(!build.path("elsewhere").exists());
    }

    let build = Build::new();
    let plan = git_plan(&repository, &rev, Some("missing"));
    let why = refused(
        &build.fetch(&plan, &repository, &proxy),
        "restore.package_build_failed",
    );
    assert!(why.contains("`missing`"), "{why}");
    assert!(build.has_no_deps());
}

#[test]
fn a_commit_with_a_long_id_is_fetched() {
    let served = tempfile::tempdir().unwrap();
    let rev = icons(served.path(), "sha256");
    assert_eq!(rev.len(), 64);
    let repository = Repository::start(&[]);
    repository.serve_git(served.path(), true);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    done(&build.fetch(&git_plan(&repository, &rev, None), &repository, &proxy));
    let dep = build.deps().join("heroicons");
    assert_eq!(git(&dep, &["rev-parse", "HEAD"]), rev);
}

#[test]
fn a_server_that_gives_out_no_commit_by_its_id_is_asked_for_its_branches() {
    let served = tempfile::tempdir().unwrap();
    let rev = icons(served.path(), "sha1");
    let repository = Repository::start(&[]);
    repository.serve_git(served.path(), false);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    done(&build.fetch(&git_plan(&repository, &rev, None), &repository, &proxy));
    let dep = build.deps().join("heroicons");
    assert_eq!(git(&dep, &["rev-parse", "HEAD"]), rev);
    // The refusal is why: the history of the branches is there.
    assert_eq!(git(&dep, &["rev-list", "--count", "origin/main"]), "3");

    // A commit that is not there.
    let build = Build::new();
    let missing = "a".repeat(40);
    let why = refused(
        &build.fetch(&git_plan(&repository, &missing, None), &repository, &proxy),
        "restore.package_build_failed",
    );
    assert!(
        why.contains(&missing) && why.contains("`heroicons`"),
        "{why}"
    );
    assert!(build.has_no_deps());
}

/// A `git` that was stopped has refused nothing: the branches are not asked
/// for, which would write as much again.
#[test]
fn a_git_that_was_stopped_is_not_started_again_for_the_branches() {
    let repository = Repository::start(&[]);
    let proxy = Proxy::start(&["localhost"]);
    let build = Build::new();
    let (programs, log) = (build.path("programs"), build.path("log"));
    std::fs::create_dir(&programs).unwrap();
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in *' fetch '*) truncate -s 600M large; sleep 60;; esac\n",
        log.display()
    );
    std::fs::write(programs.join("git"), script).unwrap();
    std::fs::set_permissions(programs.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = build
        .command(
            &git_plan(&repository, &"a".repeat(40), None),
            &repository,
            &proxy,
        )
        .env("PATH", format!("{}:/usr/bin:/bin", programs.display()))
        .output()
        .unwrap();
    let why = refused(&output, "restore.package_build_failed");
    assert!(why.contains("more than 512 MiB"), "{why}");
    let log = std::fs::read_to_string(log).unwrap();
    assert_eq!(log.matches(" fetch ").count(), 1, "{log}");
}

#[test]
fn a_git_host_that_is_denied_or_broken_has_its_own_code() {
    let served = tempfile::tempdir().unwrap();
    let rev = icons(served.path(), "sha1");
    let repository = Repository::start(&[]);
    repository.serve_git(served.path(), true);
    let plan = git_plan(&repository, &rev, None);

    let proxy = Proxy::start(&[]);
    let why = refused(
        &Build::new().fetch(&plan, &repository, &proxy),
        "restore.repository_denied",
    );
    assert!(why.contains("`localhost`"), "{why}");
    assert_eq!(proxy.seen().len(), 1);

    let proxy = Proxy::start(&["localhost"]);
    repository.break_next(2);
    done(&Build::new().fetch(&plan, &repository, &proxy));
    // Every request of the three tries is broken.
    repository.break_next(100);
    refused(
        &Build::new().fetch(&plan, &repository, &proxy),
        "restore.repository_unreachable",
    );
}

#[test]
fn a_wrong_command_line_ends_with_two() {
    for args in [
        &[][..],
        &["fetch"],
        &["fetch", "a"],
        &["fetch", "a", "b", "c"],
        &["finish"],
        &["finish", "a", "b"],
        &["compile", "a"],
    ] {
        let output = program().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("usage: openseat-mix"));
    }
    // A plan that is not one, or has a field this program does not know.
    let build = Build::new();
    for text in ["{", r#"{"repository":"https://a","hex":[],"git":[],"x":1}"#] {
        std::fs::write(build.path(FETCH_PLAN), text).unwrap();
        let output = program()
            .arg("fetch")
            .arg(build.path(FETCH_PLAN))
            .arg(build.path("project"))
            .output()
            .unwrap();
        refused(&output, "restore.package_build_failed");
    }
}

#[test]
fn every_code_is_one_of_the_hub() {
    let types = Path::new(env!("CARGO_MANIFEST_DIR")).join("../openseat-types/src/error.rs");
    let types = std::fs::read_to_string(types).unwrap();
    for code in openseat_mix::Code::ALL {
        assert!(
            types.contains(&format!("\"{}\"", code.as_str())),
            "{code:?}"
        );
    }
}

/// An environment with these programs in `bin/`.
fn environment(programs: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("bin")).unwrap();
    std::fs::create_dir_all(dir.path().join("releases/0.1.0")).unwrap();
    for name in programs {
        let path = dir.path().join("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\necho {name} \"$@\"\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn finish(environment: &Path) -> Output {
    program().arg("finish").arg(environment).output().unwrap()
}

#[test]
fn finish_names_the_release_and_refuses_two() {
    let env = environment(&["hello"]);
    // Files Mix writes beside it, which no Linux shell starts.
    std::fs::write(env.path().join("bin/hello.bat"), "").unwrap();
    std::fs::write(env.path().join("bin/notes"), "").unwrap();
    done(&finish(env.path()));
    let script = env.path().join("bin").join(RELEASE_SCRIPT);
    assert_eq!(
        std::fs::read_to_string(&script).unwrap(),
        "#!/bin/sh\n\
         if [ -n \"$RELEASE_TMP\" ]; then mkdir -p -m 0700 \"$RELEASE_TMP\" || exit 1; fi\n\
         exec \"$(dirname \"$0\")/hello\" \"$@\"\n"
    );
    let meta = std::fs::symlink_metadata(&script).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o555);
    let private = env.path().join("run/tmp");
    std::fs::create_dir(env.path().join("run")).unwrap();
    let output = Command::new(&script)
        .args(["eval", "a b"])
        .env("RELEASE_TMP", &private)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello eval a b\n");
    let mode = std::fs::metadata(&private).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o700);

    let env = environment(&["hello", "other"]);
    let why = refused(&finish(env.path()), "restore.package_build_failed");
    assert!(why.contains("`[runtime] release`"), "{why}");
    assert!(why.contains("`hello`") && why.contains("`other`"), "{why}");
    assert!(!env.path().join("bin").join(RELEASE_SCRIPT).exists());

    refused(
        &finish(environment(&[]).path()),
        "restore.package_build_failed",
    );
}

/// `mix phx.gen.release` adds `bin/server` and `bin/migrate` to every
/// release; only the release itself has a `.rel` file.
#[test]
fn finish_tells_the_release_from_the_scripts_phoenix_adds() {
    let env = environment(&["hello", "migrate", "server"]);
    std::fs::write(env.path().join("releases/0.1.0/hello.rel"), "").unwrap();
    done(&finish(env.path()));
    let script = std::fs::read_to_string(env.path().join("bin").join(RELEASE_SCRIPT)).unwrap();
    assert!(script.contains("/hello\" \"$@\""), "{script}");

    std::fs::write(env.path().join("releases/0.1.0/server.rel"), "").unwrap();
    std::fs::remove_file(env.path().join("bin").join(RELEASE_SCRIPT)).unwrap();
    let why = refused(&finish(env.path()), "restore.package_build_failed");
    assert!(why.contains("`[runtime] release`"), "{why}");
}

/// The project's code ran before `finish`, and made what it liked.
#[test]
fn finish_follows_nothing_the_project_planted() {
    use std::os::unix::fs::symlink;
    let code = "restore.package_build_failed";
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    std::fs::write(&victim, "untouched").unwrap();

    // The script's name is taken, by a link or by a file.
    let env = environment(&["hello"]);
    let script = env.path().join("bin").join(RELEASE_SCRIPT);
    symlink(&victim, &script).unwrap();
    assert!(refused(&finish(env.path()), code).contains(RELEASE_SCRIPT));
    std::fs::remove_file(&script).unwrap();
    symlink(outside.path().join("new"), &script).unwrap();
    refused(&finish(env.path()), code);
    std::fs::remove_file(&script).unwrap();
    std::fs::write(&script, "planted").unwrap();
    refused(&finish(env.path()), code);

    // `bin`, or the environment itself, is a link.
    let env = environment(&["hello"]);
    let real = environment(&["hello"]);
    std::fs::remove_dir_all(env.path().join("bin")).unwrap();
    symlink(real.path().join("bin"), env.path().join("bin")).unwrap();
    refused(&finish(env.path()), code);
    let link = outside.path().join("env");
    symlink(real.path(), &link).unwrap();
    refused(&finish(&link), code);
    assert!(!real.path().join("bin").join(RELEASE_SCRIPT).exists());

    // The release is a link, or has a name that a shell would read.
    let env = environment(&[]);
    symlink("/bin/sh", env.path().join("bin/hello")).unwrap();
    refused(&finish(env.path()), code);
    let long = "a".repeat(65);
    for name in ["$(id)", "a\"b", "Hello", "a-b", "_a", "1a", "a\nb", &long] {
        refused(&finish(environment(&[name]).path()), code);
    }

    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    assert!(!outside.path().join("new").exists());
}
