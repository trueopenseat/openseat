//! An uploaded program: the checks of the file, its key and its copy (RS6).
//! Every crafted file is one a publisher could upload.

#[path = "support/elf_craft.rs"]
mod elf_craft;
#[path = "support/toolchain.rs"]
mod toolchain;

use elf_craft::{Craft, craft, crafted, put};
use openseat_exec::backend::{EnvKind, Environments, LogSink};
use openseat_exec::env::prebuilt::{Libraries, Sandbox, check_binary};
use openseat_exec::env::{
    BuildJob, BuildOutcome, BuildRunner, BuildSettings, EnvBuilder, Libc, Platform, RECORD_FILE,
};
use openseat_exec::podman::programs::ImagePrograms;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::plan::{CheckedBinary, EnvironmentPlan};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

const BIN: &str = "dist/hello";
const MAX: u64 = 1 << 20;

fn glibc(version: &str) -> Libc {
    Libc {
        name: "glibc".into(),
        version: version.into(),
    }
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

/// A sandbox with the glibc loader, a glibc of 2.39 and its libm.
fn sandbox_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let library = craft(&Craft {
        defines: &["GLIBC_2.2.5", "GLIBC_2.39"],
        ..Craft::x86_64_dyn()
    });
    for place in [
        "lib64/ld-linux-x86-64.so.2",
        "lib/x86_64-linux-gnu/libc.so.6",
        "lib/x86_64-linux-gnu/libm.so.6",
    ] {
        write(root.path(), place, &library);
    }
    root
}

/// `bytes` as the program of a bundle, checked against the sandbox.
fn check(bytes: &[u8]) -> Result<CheckedBinary> {
    let bundle = tempfile::tempdir().unwrap();
    write(bundle.path(), BIN, bytes);
    check_in(bundle.path(), BIN, MAX)
}

/// An image that has what [`sandbox_root`] has.
fn sandbox_image() -> ImagePrograms {
    ImagePrograms {
        id: "a".repeat(64),
        inputs: String::new(),
        toolchains: Vec::new(),
        linker: None,
        libc: Some(glibc("2.39")),
        libraries: ["ld-linux-x86-64.so.2", "libc.so.6", "libm.so.6"]
            .map(str::to_owned)
            .into(),
        libraries_cut: false,
        libraries_late: false,
        loader: true,
        cargo_config: Vec::new(),
        certificates: false,
    }
}

/// Every file is judged against the root and against the image: the same
/// answer, but for the place a refusal names.
fn check_in(bundle: &Path, path: &str, max: u64) -> Result<CheckedBinary> {
    let root = sandbox_root();
    let image = sandbox_image();
    let libc = glibc("2.39");
    let sandbox = |libraries| Sandbox {
        libraries,
        arch: "x86_64",
        libc: Some(&libc),
    };
    let on_root = check_binary(bundle, path, max, &sandbox(Libraries::Root(root.path())));
    let on_image = check_binary(bundle, path, max, &sandbox(Libraries::Image(&image)));
    match (&on_root, &on_image) {
        (Ok(one), Ok(other)) => assert_eq!(one, other),
        (Err(one), Err(other)) => {
            assert_eq!(one.code, other.code);
            assert_eq!(
                one.message,
                other.message.replace("the image", "this server")
            );
        }
        _ => panic!("{on_root:?} and {on_image:?}"),
    }
    on_root
}

fn refused(result: Result<CheckedBinary>, code: ErrorCode, says: &[&str]) -> Error {
    let e = result.unwrap_err();
    assert_eq!(e.code, code, "{e}");
    for text in says {
        assert!(e.message.contains(text), "no `{text}` in: {}", e.message);
    }
    e
}

#[test]
fn each_crafted_file_gets_its_code() {
    let elf = |c: Craft<'_>| check(&craft(&c));
    let dynamic = Craft::x86_64_dyn();
    let exec = Craft::x86_64_exec();
    let lfs = b"version https://git-lfs.github.com/spec/v1\noid sha256:ab\nsize 9\n";
    let object = Craft {
        e_type: 1,
        ..exec.clone()
    };
    let narrow = Craft {
        class64: false,
        ..exec.clone()
    };
    let big_endian = Craft {
        little: false,
        ..exec.clone()
    };
    let no_entry = Craft {
        entry: 0,
        ..exec.clone()
    };
    for (file, says) in [
        (Vec::new(), "is empty"),
        (b"#!/bin/sh\necho hi\n".to_vec(), "is a script"),
        (lfs.to_vec(), "Git LFS pointer"),
        (b"MZ\x90\x00".to_vec(), "not an ELF program"),
        (craft(&object), "object file"),
        (craft(&narrow), "32-bit"),
        (craft(&big_endian), "big-endian"),
        (craft(&dynamic)[..40].to_vec(), "cut short"),
        (craft(&no_entry), "no entry point"),
    ] {
        refused(check(&file), ErrorCode::BinaryNotElf, &[BIN, says]);
    }
    // A dynamic program whose dynamic segment cannot be read.
    let (mut hidden, places) = crafted(&Craft {
        needed: &["libssl.so.3"],
        ..dynamic.clone()
    });
    put(&mut hidden, places.dynamic_header, &0u32.to_le_bytes());
    refused(check(&hidden), ErrorCode::BinaryNotElf, &["cut short"]);

    let arm = elf(Craft {
        machine: 183,
        ..exec.clone()
    });
    refused(
        arm,
        ErrorCode::BinaryWrongArchitecture,
        &["aarch64", "x86_64"],
    );
    let unknown = elf(Craft {
        machine: 9999,
        ..exec.clone()
    });
    refused(
        unknown,
        ErrorCode::BinaryWrongArchitecture,
        &["machine 9999"],
    );
    for loader in ["/lib/ld-musl-x86_64.so.1", "/tmp/ld.so", ""] {
        let result = elf(Craft {
            interp: Some(loader),
            ..dynamic.clone()
        });
        // An empty path is no path the kernel takes.
        if loader.is_empty() {
            refused(result, ErrorCode::BinaryNotElf, &[]);
        } else {
            refused(
                result,
                ErrorCode::BinaryLibcUnsupported,
                &[loader, "x86_64-unknown-linux-musl"],
            );
        }
    }
    let new = elf(Craft {
        needed: &["libc.so.6"],
        glibc: &["GLIBC_2.17", "GLIBC_2.99"],
        ..dynamic.clone()
    });
    refused(new, ErrorCode::BinaryGlibcTooNew, &["2.99", "2.39"]);
    // No version of glibc that can be compared; told with its name.
    for need in ["GLIBC_PRIVATE", "GLIBC_2.99x"] {
        let unknown = elf(Craft {
            glibc: &["GLIBC_2.17", need],
            ..dynamic.clone()
        });
        let says = [need, "x86_64-unknown-linux-musl"];
        refused(unknown, ErrorCode::BinaryLibcUnsupported, &says);
    }
    let packed = elf(Craft {
        glibc: &["GLIBC_2.17", "GLIBC_ABI_DT_RELR"],
        ..dynamic.clone()
    });
    assert_eq!(packed.unwrap().glibc.as_deref(), Some("2.36"));
    let missing = elf(Craft {
        needed: &["libc.so.6", "libssl.so.3"],
        glibc: &["GLIBC_2.34"],
        ..dynamic.clone()
    });
    let e = refused(missing, ErrorCode::BinaryLibraryMissing, &["`libssl.so.3`"]);
    assert!(!e.message.contains("libc.so.6"), "{}", e.message);

    // What is accepted, and what is found.
    let ok = elf(Craft {
        needed: &["libc.so.6", "libm.so.6"],
        glibc: &["GLIBC_2.17", "GLIBC_2.39"],
        ..dynamic.clone()
    })
    .unwrap();
    assert_eq!(
        (ok.arch.as_str(), ok.linking.as_str(), ok.glibc.as_deref()),
        ("x86_64", "dynamic", Some("2.39"))
    );
    // Static ones are accepted without a look at libraries.
    for (c, linking) in [
        (exec.clone(), "static"),
        (
            Craft {
                interp: None,
                needed: &["libssl.so.3"],
                glibc: &["GLIBC_2.99"],
                ..dynamic.clone()
            },
            "static-pie",
        ),
    ] {
        let file = craft(&c);
        let ok = check(&file).unwrap();
        assert_eq!((ok.linking.as_str(), ok.glibc), (linking, None));
        assert_eq!(ok.size, file.len() as u64);
        assert_eq!(ok.sha256, sha256(&file));
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn a_server_without_the_loader_or_glibc_takes_static_programs_only() {
    let bundle = tempfile::tempdir().unwrap();
    write(bundle.path(), "dynamic", &craft(&Craft::x86_64_dyn()));
    write(bundle.path(), "static", &craft(&Craft::x86_64_exec()));
    let root = sandbox_root();
    let (known, other) = (glibc("2.39"), glibc("none"));
    let empty = tempfile::tempdir().unwrap();
    for (root, libc) in [
        (root.path(), None),
        (root.path(), Some(&other)),
        (empty.path(), Some(&known)),
    ] {
        let sandbox = Sandbox {
            libraries: Libraries::Root(root),
            arch: "x86_64",
            libc,
        };
        refused(
            check_binary(bundle.path(), "dynamic", MAX, &sandbox),
            ErrorCode::BinaryLibcUnsupported,
            &["does not have"],
        );
        check_binary(bundle.path(), "static", MAX, &sandbox).unwrap();
    }
}

/// A dynamic program does not run in an image without glibc or its loader
/// (one with musl); a static one does. An image whose libraries are not all
/// known says so.
#[test]
fn an_uploaded_program_is_judged_against_the_image() {
    let bundle = tempfile::tempdir().unwrap();
    write(bundle.path(), "dynamic", &craft(&Craft::x86_64_dyn()));
    write(bundle.path(), "static", &craft(&Craft::x86_64_exec()));
    let ssl = Craft {
        needed: &["libc.so.6", "libssl.so.3"],
        ..Craft::x86_64_dyn()
    };
    write(bundle.path(), "ssl", &craft(&ssl));
    let on = |image: &ImagePrograms, path: &str| {
        let sandbox = Sandbox {
            libraries: Libraries::Image(image),
            arch: "x86_64",
            libc: image.libc.as_ref(),
        };
        check_binary(bundle.path(), path, MAX, &sandbox)
    };
    let mut musl = sandbox_image();
    musl.libc = None;
    let mut no_loader = sandbox_image();
    no_loader.loader = false;
    for image in [&musl, &no_loader] {
        refused(
            on(image, "dynamic"),
            ErrorCode::BinaryLibcUnsupported,
            &["the image does not have"],
        );
        on(image, "static").unwrap();
    }
    let mut image = sandbox_image();
    let missing = ErrorCode::BinaryLibraryMissing;
    let e = refused(on(&image, "ssl"), missing, &["the image", "libssl.so.3"]);
    assert!(!e.message.contains("as far as is known"), "{e}");
    image.libraries_cut = true;
    refused(on(&image, "ssl"), missing, &["as far as is known"]);
    image.libraries.insert("libssl.so.3".into());
    on(&image, "ssl").unwrap();
}

#[test]
fn a_file_is_measured_before_it_is_read() {
    let bundle = tempfile::tempdir().unwrap();
    let path = write(bundle.path(), BIN, &craft(&Craft::x86_64_exec()));
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(MAX).unwrap();
    assert_eq!(check_in(bundle.path(), BIN, MAX).unwrap().size, MAX);
    file.set_len(MAX + 1).unwrap();
    refused(
        check_in(bundle.path(), BIN, MAX),
        ErrorCode::BinaryTooLarge,
        &["1048577", "1048576", "rust.binary_max_size"],
    );
    // 8 TiB with no byte on the disk: the answer comes without reading it.
    if file.set_len(8 << 40).is_ok() {
        let started = std::time::Instant::now();
        refused(
            check_in(bundle.path(), BIN, MAX),
            ErrorCode::BinaryTooLarge,
            &[],
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

fn pipe(path: &Path) {
    rustix::fs::mknodat(
        rustix::fs::CWD,
        path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o644),
        0,
    )
    .unwrap();
}

#[test]
fn what_is_not_a_plain_file_of_the_bundle_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    let good = craft(&Craft::x86_64_exec());
    write(&outside, "good", &good);
    // Whoever opens it to read, and waits, never comes back.
    pipe(&outside.join("pipe"));
    let bundle = tmp.path().join("bundle");
    write(&bundle, BIN, &good);
    write(&bundle, "-hello", &good);
    write(&bundle, ".hidden", &good);
    write(&bundle, "two words", &good);
    write(&bundle, "plain", b"text");
    pipe(&bundle.join("pipe"));
    std::fs::create_dir(bundle.join("directory")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(bundle.join("socket")).unwrap();
    for (name, target) in [
        ("linked", "dist/hello"),
        ("outer", "../outside/good"),
        ("absolute", outside.join("good").to_str().unwrap()),
        ("to-pipe", "../outside/pipe"),
        ("directories", "../outside"),
        ("inner", "dist"),
        ("loop", "loop"),
        ("dangling", "nowhere"),
    ] {
        symlink(target, bundle.join(name)).unwrap();
    }
    let (sent, answers) = std::sync::mpsc::channel();
    let places = bundle.clone();
    // On a thread of its own: to wait on a pipe is a failure, not a hang.
    std::thread::spawn(move || {
        let not_elf = ErrorCode::BinaryNotElf;
        let no_path = ErrorCode::PlanInvalidProjectFile;
        let long = format!("{}hello", "d/".repeat(254));
        // A part of 255 bytes can be a name, and is not there.
        let part = |length| format!("{}/hello", "d".repeat(length));
        let (longest, too_long) = (part(255), part(256));
        for (path, code) in [
            ("linked", not_elf),
            ("outer", not_elf),
            ("absolute", not_elf),
            ("to-pipe", not_elf),
            ("directories/good", not_elf),
            ("directories/pipe", not_elf),
            ("inner/hello", not_elf),
            ("loop", not_elf),
            ("loop/hello", not_elf),
            ("dangling", not_elf),
            ("pipe", not_elf),
            ("socket", not_elf),
            ("directory", not_elf),
            ("plain/hello", not_elf),
            ("none", no_path),
            ("dist/none", no_path),
            ("../outside/good", no_path),
            ("dist/../dist/hello", no_path),
            ("dist/..", no_path),
            ("./dist/hello", no_path),
            ("dist//hello", no_path),
            ("dist/hello/", no_path),
            ("", no_path),
            ("/bin/true", no_path),
            ("-hello", no_path),
            (".hidden", no_path),
            ("two words", no_path),
            ("dist/hello\0", no_path),
            ("dist/hel\nlo", no_path),
            (long.as_str(), no_path),
            (longest.as_str(), no_path),
            (too_long.as_str(), no_path),
        ] {
            let result = check_in(&places, path, MAX);
            sent.send((path.to_owned(), code, result)).unwrap();
        }
        let _ = sent.send((BIN.to_owned(), not_elf, check_in(&places, BIN, MAX)));
    });
    let mut seen = 0;
    loop {
        let (path, code, result) = answers
            .recv_timeout(Duration::from_secs(60))
            .expect("a check waited: it opened a pipe");
        if path == BIN {
            result.unwrap();
            break;
        }
        let e = result.expect_err(&path);
        assert_eq!(e.code, code, "{path:?}: {e}");
        assert!(!e.message.contains(['\n', '\0']), "{:?}", e.message);
        // No place of the Hub is told.
        assert!(
            !e.message.contains(tmp.path().to_str().unwrap()),
            "{}",
            e.message
        );
        seen += 1;
    }
    assert_eq!(seen, 32);
    // A bundle at a place behind a link is the Hub's own affair.
    symlink(&bundle, tmp.path().join("current")).unwrap();
    check_in(&tmp.path().join("current"), BIN, MAX).unwrap();
}

#[test]
fn a_text_from_the_file_is_shown_short_and_escaped() {
    let many: Vec<String> = (0..400).map(|n| format!("libx{n}.so")).collect();
    let mut names: Vec<&str> = vec!["lib\x1b[31m\nred.so", "../lib64/ld-linux-x86-64.so.2"];
    let long = "l".repeat(1000);
    names.push(&long);
    names.extend(many.iter().map(String::as_str));
    let e = refused(
        check(&craft(&Craft {
            needed: &names,
            ..Craft::x86_64_dyn()
        })),
        ErrorCode::BinaryLibraryMissing,
        &["../lib64/ld-linux", "and 393 more"],
    );
    assert!(!e.message.contains(char::is_control), "{:?}", e.message);
    assert!(e.message.len() < 1500, "{} bytes", e.message.len());
    let loader = format!("/\x1b]0;{}", "x".repeat(3000));
    let e = refused(
        check(&craft(&Craft {
            interp: Some(&loader),
            ..Craft::x86_64_dyn()
        })),
        ErrorCode::BinaryLibcUnsupported,
        &[],
    );
    assert!(!e.message.contains(char::is_control), "{:?}", e.message);
    assert!(e.message.len() < 1000, "{} bytes", e.message.len());
}

/// A runner that runs nothing: an uploaded program is never built.
struct NoBuild;

impl BuildRunner for NoBuild {
    async fn run(&self, _job: &BuildJob) -> Result<BuildOutcome> {
        panic!("a build was started for an uploaded program");
    }
    fn discard(
        &self,
        _key: &str,
        _build: openseat_types::id::BuildId,
    ) -> openseat_exec::BoxFuture<'static, Result<()>> {
        panic!("the runner was asked to discard a copy");
    }
}

fn platform(libc: &str) -> Platform {
    Platform {
        os: "ubuntu".into(),
        os_version: "24.04".into(),
        arch: "x86_64".into(),
        libc: Some(glibc(libc)),
    }
}

fn builder(dir: &Path, libc: &str) -> EnvBuilder {
    EnvBuilder::with_platform(
        Layout::new(dir.join("data"), dir.join("run")),
        BuildSettings::default(),
        platform(libc),
    )
}

fn checked_plan(b: &EnvBuilder, bundle: &Path, path: &str) -> EnvironmentPlan {
    EnvironmentPlan::PrebuiltBinary {
        path: path.into(),
        checked: Some(Environments::check_binary(b, bundle, path, 64 << 20).unwrap()),
    }
}

#[test]
fn the_key_is_the_files_and_the_spaces() {
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    let good = craft(&Craft::x86_64_exec());
    let mut other = good.clone();
    *other.last_mut().unwrap() ^= 1;
    write(&bundle, BIN, &good);
    write(&bundle, "out/hello", &good);
    write(&bundle, "out/hello.bin", &good);
    write(&bundle, "changed/hello", &other);
    let b = builder(tmp.path(), "2.39");
    let space: SpaceId = "01890a5d-ac96-774b-bcce-b302099a8057".parse().unwrap();
    let key = |b: &EnvBuilder, path: &str, space: SpaceId| {
        let spec = b
            .plan(&checked_plan(b, &bundle, path), &bundle, space)
            .unwrap();
        assert_eq!(spec.kind, EnvKind::PrebuiltBinary);
        assert_eq!(spec.private_space_id, Some(space));
        assert_eq!(spec.interpreter.path, PathBuf::new());
        assert!(spec.rust.is_none() && spec.steps.is_empty());
        spec.key
    };
    let first = key(&b, BIN, space);
    // Pinned: a release that changes it copies every program again.
    assert_eq!(
        first,
        "e5dda6b1924093feff6ded20c6b3cfdb05afaa22a3539aedd9278ee6c835e31d"
    );
    assert_eq!(first, key(&b, "out/hello", space));
    assert_ne!(first, key(&b, "changed/hello", space), "one byte");
    assert_ne!(first, key(&b, "out/hello.bin", space), "the name");
    assert_ne!(first, key(&b, BIN, SpaceId::new()), "the space");
    let newer = builder(tmp.path(), "2.40");
    assert_ne!(first, key(&newer, BIN, space), "the C library");
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|all| {
            all.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_copy_holds_the_program_and_nothing_else() {
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    let good = craft(&Craft::x86_64_exec());
    let source = write(&bundle, BIN, &good);
    write(&bundle, "dist/hello.txt", b"beside it");
    std::fs::set_permissions(&source, PermissionsExt::from_mode(0o4755)).unwrap();
    let b = builder(tmp.path(), "2.39");
    let spec = b
        .plan(&checked_plan(&b, &bundle, BIN), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let made = b.prepare(spec.clone(), sink, &NoBuild).await.unwrap();
    assert!(!made.reused);
    let mut expected = vec!["bin".to_owned(), RECORD_FILE.to_owned()];
    expected.sort();
    assert_eq!(entries(&made.path), expected);
    assert_eq!(entries(&made.path.join("bin")), ["hello"]);
    let program = made.path.join("bin/hello");
    assert_eq!(mode(&program), 0o555, "no set-id bit");
    assert_eq!(std::fs::read(&program).unwrap(), good);
    assert_eq!(mode(&made.path), 0o555);
    let record = b.record(&spec.key).unwrap();
    assert_eq!(record.kind, EnvKind::PrebuiltBinary);
    assert_eq!(record.private_space_id, spec.private_space_id);
    let log = lines.lock().unwrap().join("\n");
    assert!(
        log.contains("binary   hello, 0.0 MiB, ELF x86_64 static"),
        "{log}"
    );
    assert!(log.contains(&sha256(&good)), "{log}");
    assert!(log.contains("was not built by the Hub"), "{log}");
    assert!(!log.contains(tmp.path().to_str().unwrap()), "{log}");
    // The second finds it; the bundle may be gone by then.
    std::fs::remove_dir_all(&bundle).unwrap();
    let again = b.prepare(spec, LogSink::discard(), &NoBuild).await.unwrap();
    assert!(again.reused);
    assert_eq!(b.builds_run(), 1, "one copy was made");
    assert!(entries(&tmp.path().join("data/builds")).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_changed_after_its_check_is_refused() {
    let good = craft(&Craft::x86_64_exec());
    let mut swapped = good.clone();
    *swapped.last_mut().unwrap() ^= 1;
    let longer = [&good[..], b"x"].concat();
    type Change = Box<dyn Fn(&Path)>;
    let to = |bytes: Vec<u8>| -> Change { Box::new(move |p| std::fs::write(p, &bytes).unwrap()) };
    let same = good.clone();
    let changes: Vec<(&str, Change)> = vec![
        ("other bytes", to(swapped)),
        ("a longer file", to(longer)),
        ("a shorter file", to(good[..good.len() - 1].to_vec())),
        ("an empty file", to(Vec::new())),
        ("no file", Box::new(|p| std::fs::remove_file(p).unwrap())),
        (
            "a link to the same bytes",
            Box::new(move |p| {
                std::fs::write(p.with_file_name("real"), &same).unwrap();
                std::fs::remove_file(p).unwrap();
                symlink("real", p).unwrap();
            }),
        ),
        (
            "a pipe",
            Box::new(|p| {
                std::fs::remove_file(p).unwrap();
                pipe(p);
            }),
        ),
        (
            "a linked directory",
            Box::new(|p| {
                let (dir, moved) = (p.parent().unwrap(), p.ancestors().nth(2).unwrap());
                std::fs::rename(dir, moved.join("moved")).unwrap();
                symlink("moved", dir).unwrap();
            }),
        ),
    ];
    for (what, change) in changes {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        let file = write(&bundle, BIN, &good);
        let b = builder(tmp.path(), "2.39");
        let spec = b
            .plan(&checked_plan(&b, &bundle, BIN), &bundle, SpaceId::new())
            .unwrap();
        change(&file);
        let made = b.prepare(spec.clone(), LogSink::discard(), &NoBuild);
        let e = tokio::time::timeout(Duration::from_secs(60), made)
            .await
            .unwrap_or_else(|_| panic!("{what}: it waited"))
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RequestInvalid, "{what}: {e}");
        assert_eq!(
            e.message, "the bundle changed after it was planned; deploy again",
            "{what}"
        );
        // No environment is left, no note and nothing half made.
        assert!(b.record(&spec.key).is_none(), "{what}");
        let left = entries(&tmp.path().join("data/envs"));
        assert!(left.is_empty(), "{what}: {left:?}");
    }
}

/// The hash alone does not say that the headers were those of the file: the
/// copy is checked again, where nobody changes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_found_must_be_true_of_the_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    write(&bundle, BIN, &craft(&Craft::x86_64_exec()));
    let arm = craft(&Craft {
        machine: 183,
        ..Craft::x86_64_exec()
    });
    write(&bundle, "dist/arm", &arm);
    write(&bundle, "dist/text", b"#!/bin/sh\n");
    let b = builder(tmp.path(), "2.39");
    let truth = Environments::check_binary(&b, &bundle, BIN, MAX).unwrap();
    let of = |bytes: &[u8]| CheckedBinary {
        sha256: sha256(bytes),
        size: bytes.len() as u64,
        ..truth.clone()
    };
    for (path, checked, code) in [
        (
            BIN,
            CheckedBinary {
                linking: "dynamic".into(),
                ..truth.clone()
            },
            ErrorCode::RequestInvalid,
        ),
        (
            BIN,
            CheckedBinary {
                glibc: Some("2.17".into()),
                ..truth.clone()
            },
            ErrorCode::RequestInvalid,
        ),
        ("dist/arm", of(&arm), ErrorCode::BinaryWrongArchitecture),
        ("dist/text", of(b"#!/bin/sh\n"), ErrorCode::BinaryNotElf),
    ] {
        let plan = EnvironmentPlan::PrebuiltBinary {
            path: path.into(),
            checked: Some(checked),
        };
        let spec = b.plan(&plan, &bundle, SpaceId::new()).unwrap();
        let e = b
            .prepare(spec, LogSink::discard(), &NoBuild)
            .await
            .unwrap_err();
        assert_eq!(e.code, code, "{path}: {e}");
        assert!(entries(&tmp.path().join("data/envs")).is_empty(), "{path}");
    }
}

/// A deployment that is cancelled during the copy leaves nothing that a
/// later one takes for the program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_is_cut_off_leaves_nothing_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    let mut good = craft(&Craft::x86_64_exec());
    good.resize(24 << 20, 7);
    write(&bundle, BIN, &good);
    let b = builder(tmp.path(), "2.39");
    let plan = checked_plan(&b, &bundle, BIN);
    let mut cut = 0;
    for wait in [1, 2, 4, 8, 16, 32] {
        let spec = b.plan(&plan, &bundle, SpaceId::new()).unwrap();
        let call = b.prepare(spec.clone(), LogSink::discard(), &NoBuild);
        cut += usize::from(
            tokio::time::timeout(Duration::from_millis(wait), call)
                .await
                .is_err(),
        );
        // It waits for the key's lock, which the cut copy still holds.
        let made = b.prepare(spec, LogSink::discard(), &NoBuild).await.unwrap();
        assert_eq!(std::fs::read(made.path.join("bin/hello")).unwrap(), good);
    }
    assert!(cut > 0, "no copy was cut off");
    let left = entries(&tmp.path().join("data/envs"));
    assert_eq!(left.len(), 6, "{left:?}");
    assert!(left.iter().all(|name| !name.starts_with('.')), "{left:?}");
}

/// Builds `rust-std` as a publisher would, on their own machine.
fn real_program(toolchain: &toolchain::TestToolchain, into: &Path) -> Vec<u8> {
    let project = into.join("project");
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/rust-std");
    for file in ["Cargo.toml", "Cargo.lock", "src/main.rs"] {
        write(&project, file, &std::fs::read(from.join(file)).unwrap());
    }
    let bin = toolchain.cargo.parent().unwrap().to_str().unwrap();
    let output = std::process::Command::new(&toolchain.cargo)
        .args(["build", "--frozen", "--offline", "--release"])
        .current_dir(&project)
        .env_clear()
        .env("PATH", format!("{bin}:/usr/bin:/bin"))
        .env("HOME", into)
        .env("CARGO_HOME", into.join("cargo-home"))
        .env("RUSTC", &toolchain.rustc)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(project.join("target/release/rust-std")).unwrap()
}

/// Ends the program when the test does.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_program_is_checked_and_copied() {
    use std::io::{Read, Write};
    let Some(toolchain) = toolchain::toolchain_or_skip("a_real_program_is_checked_and_copied")
    else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    write(&bundle, BIN, &real_program(&toolchain, tmp.path()));
    let b = EnvBuilder::new(
        Layout::new(tmp.path().join("data"), tmp.path().join("run")),
        BuildSettings::default(),
    );
    let plan = checked_plan(&b, &bundle, BIN);
    let EnvironmentPlan::PrebuiltBinary {
        checked: Some(checked),
        ..
    } = &plan
    else {
        unreachable!()
    };
    assert_eq!(checked.arch, std::env::consts::ARCH);
    if cfg!(target_env = "gnu") {
        assert_eq!(checked.linking, "dynamic");
        assert!(checked.glibc.as_ref().is_some_and(|v| v.starts_with("2.")));
    }
    let spec = b.plan(&plan, &bundle, SpaceId::new()).unwrap();
    let made = b.prepare(spec, LogSink::discard(), &NoBuild).await.unwrap();
    let socket = tmp.path().join("s");
    let _running = Running(
        std::process::Command::new(made.path.join("bin/hello"))
            .env_clear()
            .env("OPENSEAT_SOCKET", &socket)
            .spawn()
            .unwrap(),
    );
    let started = std::time::Instant::now();
    let mut stream = loop {
        match std::os::unix::net::UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(e) if started.elapsed() > Duration::from_secs(20) => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    stream.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.ends_with("\r\n\r\nhello"), "{answer}");
}
