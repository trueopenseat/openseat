//! What the builds of Rust programs in an image ask of the shim's binary
//! (RS10): a `relay` that relays nothing, `take-program`, and
//! `selftest --programs`.

use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// The shim tested: the one Cargo built for these tests, or the one
/// `OPENSEAT_TEST_SHIM` names (the static build, for instance).
static SHIM: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    std::env::var("OPENSEAT_TEST_SHIM").unwrap_or_else(|_| env!("CARGO_BIN_EXE_shim").to_owned())
});

fn shim(args: &[&str]) -> Output {
    Command::new(&*SHIM)
        .args(args)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// An executable shell script.
fn script(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

// ------------------------------------------------------------------- relay

/// A build's step that must reach no network has no relay at all: nothing
/// listens, and the command, its log and its status are as with one. One of
/// the two options alone is a mistake, not a relay that is left out.
#[test]
fn a_relay_without_a_socket_listens_on_nothing_and_runs_its_command() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    std::fs::write(&log, b"").unwrap();
    let script = format!("{} probe net 127.0.0.1:3128; exit 7", *SHIM);
    let output = shim(&["relay", "--log", text(&log), "--", "/bin/sh", "-c", &script]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    let said = std::fs::read_to_string(&log).unwrap();
    assert!(said.contains("\"ok\":false"), "{said}");
    assert!(said.contains("ECONNREFUSED"), "{said}");
    for half in [["--socket", "/none/p"], ["--port", "3128"]] {
        let output = shim(&[
            "relay",
            half[0],
            half[1],
            "--log",
            text(&log),
            "--",
            "/bin/true",
        ]);
        assert_eq!(output.status.code(), Some(2), "{half:?} {output:?}");
    }
}

// ------------------------------------------------------------ take-program

struct Tree {
    dir: tempfile::TempDir,
    env: PathBuf,
}

impl Tree {
    fn new() -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir(&env).unwrap();
        Tree { dir, env }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn take(&self, from: &Path, name: &str, max: &str) -> Output {
        shim(&[
            "take-program",
            "--from",
            text(from),
            "--env",
            text(&self.env),
            "--name",
            name,
            "--max-bytes",
            max,
        ])
    }

    fn entries(&self) -> Vec<String> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&self.env).unwrap().flatten() {
            let name = entry.file_name().into_string().unwrap();
            if entry.file_type().unwrap().is_dir() {
                for inner in std::fs::read_dir(entry.path()).unwrap().flatten() {
                    found.push(format!("{name}/{}", inner.file_name().to_str().unwrap()));
                }
            }
            found.push(name);
        }
        found.sort();
        found
    }
}

/// The program is copied as `bin/<name>` with the mode 0555, whatever mode
/// the built file has, and nothing else is in the environment.
#[test]
fn take_program_copies_one_regular_file() {
    let tree = Tree::new();
    let built = tree.path("built");
    std::fs::write(&built, b"the program").unwrap();
    std::fs::set_permissions(&built, std::fs::Permissions::from_mode(0o4711)).unwrap();
    let output = tree.take(&built, "hello", "11");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(tree.entries(), ["bin", "bin/hello"]);
    let program = tree.env.join("bin/hello");
    assert_eq!(std::fs::read(&program).unwrap(), b"the program");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o7777;
    assert_eq!(mode(&program), 0o555);
    assert_eq!(mode(&tree.env.join("bin")), 0o755);
    // What is there is never replaced.
    let output = tree.take(&built, "hello", "11");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(std::fs::read(&program).unwrap(), b"the program");
}

/// The built file is the project's code's work: what is no regular file, a
/// link on the way to it, or too large, is refused, nothing is left, and a
/// pipe does not hold the shim.
#[test]
fn take_program_refuses_a_link_a_pipe_a_directory_and_a_file_past_its_size() {
    let tree = Tree::new();
    let real = tree.path("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("program"), b"the program").unwrap();
    symlink(real.join("program"), tree.path("link")).unwrap();
    symlink(&real, tree.path("linked")).unwrap();
    std::fs::create_dir(tree.path("directory")).unwrap();
    let pipe = tree.path("pipe");
    rustix::fs::mkfifoat(rustix::fs::CWD, &pipe, rustix::fs::Mode::from(0o644)).unwrap();
    let started = Instant::now();
    for from in [
        "link",
        "linked/program",
        "directory",
        "pipe",
        "none",
        "real/../real/program",
    ] {
        let output = tree.take(&tree.path(from), "hello", "1000");
        assert_eq!(output.status.code(), Some(1), "{from}: {output:?}");
        assert!(tree.entries().is_empty(), "{from}: {:?}", tree.entries());
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    let output = tree.take(&real.join("program"), "hello", "10");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("10 bytes"),
        "{output:?}"
    );
    assert!(tree.entries().is_empty(), "{:?}", tree.entries());
    for name in ["", ".", "..", "a/b", "../x", "a\nb"] {
        let output = tree.take(&real.join("program"), name, "1000");
        assert_eq!(output.status.code(), Some(1), "{name:?}: {output:?}");
        assert!(tree.entries().is_empty(), "{name:?}");
    }
    // An environment that is a link is not entered.
    let elsewhere = tree.path("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::remove_dir(&tree.env).unwrap();
    symlink(&elsewhere, &tree.env).unwrap();
    let output = tree.take(&real.join("program"), "hello", "1000");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    // A command line that is not one.
    for bad in [&["take-program"][..], &["take-program", "--from", "/x"]] {
        assert_eq!(shim(bad).status.code(), Some(2), "{bad:?}");
    }
}

// ------------------------------------------------------ selftest --programs

/// The first 20 bytes of an ELF file of `class` (1: 32-bit, 2: 64-bit) for
/// `machine`, and some more.
fn library(class: u8, machine: u16) -> Vec<u8> {
    let mut bytes = b"\x7fELF".to_vec();
    bytes.extend([class, 1, 1]);
    bytes.resize(18, 0);
    bytes.extend(machine.to_le_bytes());
    bytes.extend(b" and the rest\n\0\xff");
    bytes
}

fn this_machine() -> u16 {
    match std::env::consts::ARCH {
        "aarch64" => 183,
        "x86_64" => 62,
        other => panic!("give the ELF number of {other}"),
    }
}

/// The JSON line of an answer, and the bytes after it.
fn answer(args: &[&str]) -> (String, Vec<u8>) {
    let output = shim(args);
    assert!(output.status.success(), "{args:?} {output:?}");
    let end = output.stdout.iter().position(|b| *b == b'\n').unwrap();
    let line = String::from_utf8(output.stdout[..end].to_vec()).unwrap();
    (line, output.stdout[end + 1..].to_vec())
}

/// One answer has what each toolchain says, the first linker, the names of
/// the libraries of this architecture, the files that are there, and the C
/// library itself after the line.
#[test]
fn the_programs_answer_has_toolchains_libraries_and_the_c_library() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    script(
        &at("rust/bin/cargo"),
        "echo \"cargo 1.97.0 $*\"; echo noise >&2",
    );
    script(
        &at("rust/bin/rustc"),
        "echo \"rustc 1.97.0 $*\"; echo 'release: 1.97.0'",
    );
    let (first, second) = (at("lib/one"), at("lib/two"));
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let good = library(2, this_machine());
    std::fs::write(first.join("libgood.so.1"), &good).unwrap();
    symlink("libgood.so.1", first.join("libgood.so")).unwrap();
    std::fs::write(first.join("libsmall.so.1"), library(1, this_machine())).unwrap();
    std::fs::write(first.join("libother.so.1"), library(2, 243)).unwrap();
    std::fs::write(first.join("libtext.so"), "INPUT(libgood.so.1)").unwrap();
    std::fs::write(first.join("libbad\n.so"), &good).unwrap();
    std::fs::create_dir(first.join("libdir.so")).unwrap();
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        first.join("libpipe.so"),
        rustix::fs::Mode::from(0o644),
    )
    .unwrap();
    // A 32-bit C library comes first and is passed over.
    std::fs::write(first.join("libc.so.6"), library(1, this_machine())).unwrap();
    let mut libc = good.clone();
    libc.extend(b"GLIBC_2.41");
    std::fs::write(second.join("libc.so.6"), &libc).unwrap();
    std::fs::create_dir(at(".cargo")).unwrap();
    std::fs::write(at(".cargo/config.toml"), "").unwrap();
    std::fs::write(at("certificates"), "a certificate").unwrap();
    std::fs::write(at("empty"), "").unwrap();
    script(&at("cc"), "true");
    script(&at("ld.so"), "true");
    let (line, rest) = answer(&[
        "selftest",
        "--programs",
        "--toolchain",
        text(&at("rust/bin/cargo")),
        "--toolchain",
        text(&at("none/cargo")),
        "--linker",
        text(&at("nocc")),
        "--linker",
        text(&at("cc")),
        "--loader",
        text(&at("ld.so")),
        "--loader",
        text(&at("empty")),
        "--library-dir",
        text(&at("lib/none")),
        "--library-dir",
        text(&first),
        "--library-dir",
        text(&second),
        "--config",
        text(&at(".cargo/config")),
        "--config",
        text(&at(".cargo/config.toml")),
        "--certificates",
        text(&at("empty")),
        "--certificates",
        text(&at("certificates")),
    ]);
    for part in [
        r#""output":"cargo 1.97.0 -V\n""#,
        r#""output":"rustc 1.97.0 -vV\nrelease: 1.97.0\n""#,
        r#""libraries":["libc.so.6","libgood.so","libgood.so.1"],"libraries_cut":false"#,
        &format!(r#""linkers":["{}"]"#, text(&at("cc"))),
        &format!(r#""loaders":["{}"]"#, text(&at("ld.so"))),
        r#""libraries_late":false"#,
        &format!(r#""configs":["{}"]"#, text(&at(".cargo/config.toml"))),
        &format!(r#""certificates":["{}"]"#, text(&at("certificates"))),
        &format!(
            r#""libc":{{"path":"{}","size":{}}}"#,
            text(&second.join("libc.so.6")),
            libc.len()
        ),
        &format!(r#""cargo":"{}""#, text(&at("none/cargo"))),
        r#""ran":false"#,
    ] {
        assert!(line.contains(part), "{part} is not in {line}");
    }
    assert!(!line.contains("noise"), "{line}");
    assert!(!line.contains("undecided"), "{line}");
    assert_eq!(rest, libc);
    // Without a C library nothing follows the line; into `--out` it goes
    // as it goes to the standard output.
    let out = at("answer");
    std::fs::write(&out, "").unwrap();
    let output = shim(&["selftest", "--out", text(&out), "--programs"]);
    assert!(
        output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    let said = std::fs::read_to_string(&out).unwrap();
    assert!(said.contains(r#""libc":null"#) && said.ends_with("}\n"));
    assert_eq!(said.lines().count(), 1);
    // The other self-test's options are not taken.
    for bad in [
        &["selftest", "--programs", "--interpreter", "/bin/sh"][..],
        &["selftest", "--programs", "--toolchain"],
        &["selftest", "--toolchain", "/bin/sh"],
    ] {
        assert_eq!(shim(bad).status.code(), Some(2), "{bad:?}");
    }
}

/// rustup's `cargo` would choose, and fetch, a toolchain when it runs: it is
/// said and not run.
#[test]
fn a_rustup_proxy_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let body = format!("echo ran >> {}; echo 'cargo 1.97.0'", ran.display());
    // By its name, as one file under two names, and as two equal files.
    let named = dir.path().join("named/bin");
    script(&named.join("rustup"), &body);
    symlink("rustup", named.join("cargo")).unwrap();
    script(&named.join("rustc"), "true");
    let linked = dir.path().join("linked/bin");
    script(&linked.join("cargo"), &body);
    std::fs::hard_link(linked.join("cargo"), linked.join("rustc")).unwrap();
    let equal = dir.path().join("equal/bin");
    script(&equal.join("cargo"), &body);
    script(&equal.join("rustc"), &body);
    for bin in [named, linked, equal] {
        let (line, _) = answer(&[
            "selftest",
            "--programs",
            "--toolchain",
            text(&bin.join("cargo")),
        ]);
        assert!(line.contains(r#""rustup":true"#), "{line}");
        assert!(!ran.exists(), "{} ran", bin.display());
    }
}

/// What the image makes large or slow does not make the answer so: at most
/// 8,192 names, 64 KiB of each program's output, 16 MiB of a C library, and
/// 10 s for a program.
#[test]
fn the_answer_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let many = dir.path().join("many");
    std::fs::create_dir(&many).unwrap();
    std::fs::write(many.join("lib.so"), library(2, this_machine())).unwrap();
    for n in 0..8200 {
        std::fs::hard_link(many.join("lib.so"), many.join(format!("lib{n}.so"))).unwrap();
    }
    let large = dir.path().join("large");
    std::fs::create_dir(&large).unwrap();
    let libc = large.join("libc.so.6");
    std::fs::write(&libc, library(2, this_machine())).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&libc)
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    script(
        &dir.path().join("bin/cargo"),
        "head -c 1000000 /dev/zero | tr '\\0' x",
    );
    script(&dir.path().join("bin/rustc"), "sleep 300");
    let started = Instant::now();
    let (line, rest) = answer(&[
        "selftest",
        "--programs",
        "--toolchain",
        text(&dir.path().join("bin/cargo")),
        "--library-dir",
        text(&many),
        "--library-dir",
        text(&large),
    ]);
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert!(line.contains(r#""libraries_cut":true"#));
    assert_eq!(line.matches(".so\"").count(), 8192);
    assert_eq!(line.matches('x').count() / 1024, 64);
    assert!(line.contains(r#""error":"did not answer within 10 s","undecided":true"#));
    assert!(line.contains(r#""libc":null"#));
    assert!(rest.is_empty());
}

/// What may be otherwise the next time is marked as such, in both forms: a
/// program ended by a signal. What is the image's own is not: a file that is
/// not there, one of no form the system runs, and a status.
#[test]
fn an_answer_says_what_it_does_not_decide() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    script(&at("killed/cargo"), "kill -9 $$");
    script(&at("killed/rustc"), "exit 3");
    script(&at("text/cargo"), "true");
    std::fs::write(at("text/cargo"), "no program").unwrap();
    std::fs::write(at("text/rustc"), "#!/none/interpreter\n").unwrap();
    let executable = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(at("text/rustc"), executable).unwrap();
    for (cargo, decided, undecided) in [
        ("killed/cargo", 1, 1),
        ("text/cargo", 2, 0),
        ("none/cargo", 2, 0),
    ] {
        let (cargo, rustc) = (at(cargo), at(cargo).with_file_name("rustc"));
        let (line, _) = answer(&["selftest", "--programs", "--toolchain", text(&cargo)]);
        assert_eq!(
            line.matches(r#""undecided":true"#).count(),
            undecided,
            "{line}"
        );
        assert_eq!(
            line.matches(r#""ran":"#).count(),
            decided + undecided,
            "{line}"
        );
        let (line, _) = answer(&[
            "selftest",
            "--interpreter",
            text(&cargo),
            "--interpreter",
            text(&rustc),
        ]);
        assert_eq!(
            line.matches(r#""undecided":true"#).count(),
            undecided,
            "{line}"
        );
    }
}

/// The answer's file is on the host's disk and open to every program of the
/// image: none makes it, or another file, larger than 64 MiB, and the shim
/// says that its own answer did not go in.
#[test]
fn a_program_of_the_image_cannot_fill_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("answer");
    let most = 64 << 20;
    script(
        &dir.path().join("python3"),
        &format!(
            "ulimit -f unlimited; head -c 100000000 /dev/zero >> {}",
            text(&out)
        ),
    );
    std::fs::copy(dir.path().join("python3"), dir.path().join("cargo")).unwrap();
    let (python, cargo) = (dir.path().join("python3"), dir.path().join("cargo"));
    for args in [
        ["--interpreter", text(&python)],
        ["--toolchain", text(&cargo)],
    ] {
        std::fs::write(&out, "").unwrap();
        let mut all = vec!["selftest", "--out", text(&out)];
        all.extend((args[0] == "--toolchain").then_some("--programs"));
        all.extend(args);
        let output = shim(&all);
        assert_eq!(std::fs::metadata(&out).unwrap().len(), most, "{output:?}");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    }
}
