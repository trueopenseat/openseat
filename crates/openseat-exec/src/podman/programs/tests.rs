use super::*;
use crate::env::elf::tests::elf_craft::{Craft, craft};
use serde_json::{Value, json};

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CARGO: &str = "/opt/rust/bin/cargo";

fn listed(version: &str) -> Vec<Interpreter> {
    vec![Interpreter {
        version: version.into(),
        path: CARGO.into(),
    }]
}

fn good() -> Value {
    json!({
        "arch": "x86_64",
        "toolchains": [{
            "cargo": CARGO, "rustup": false,
            "cargo_says": {"ran": true, "status": 0, "output": "cargo 1.97.0 (abc 2026-10-01)\n"},
            "rustc_says": {"ran": true, "status": 0,
                           "output": toolchain::tests::RUSTC_VV},
        }],
        "linkers": ["/usr/bin/gcc", "/usr/bin/cc"],
        "configs": [],
        "certificates": ["/etc/ssl/cert.pem"],
        "libraries": ["libc.so.6", "libssl.so.3"],
        "libraries_cut": false,
        "libraries_late": false,
        "loaders": ["/lib64/ld-linux-x86-64.so.2"],
        "libc": null,
    })
}

fn ended(answer: &[u8]) -> Ended {
    Ended {
        answer: answer.to_vec(),
        status: 0,
    }
}

fn judged(answer: &Value, rest: &[u8]) -> Result<ImagePrograms, String> {
    let mut bytes = format!("{answer}\n").into_bytes();
    bytes.extend(rest);
    judge_programs(&ended(&bytes), ID, &listed("1.97"), "x86_64")
}

#[test]
fn a_good_answer_gives_the_toolchain_the_linker_and_the_libraries() {
    let found = judged(&good(), b"").unwrap();
    let toolchain = found.toolchains[0].found.clone().unwrap();
    assert_eq!(
        (toolchain.listed.as_str(), toolchain.release.as_str()),
        ("1.97", "1.97.0")
    );
    assert_eq!(toolchain.verbose, toolchain::tests::RUSTC_VV);
    assert_eq!(found.linker.as_deref(), Some(Path::new("/usr/bin/cc")));
    assert!(found.certificates && found.libraries.contains("libssl.so.3"));
    let offer = found.offer();
    assert_eq!(offer.usable, listed("1.97"));
    assert!(offer.problems.is_empty() && offer.notes.is_empty());
    // It is read back as written; what is not it is an error, never "none".
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_programs(dir.path(), ID), Ok(None));
    write_programs(dir.path(), &found).unwrap();
    assert_eq!(read_programs(dir.path(), ID), Ok(Some(found.clone())));
    let other = "b".repeat(64);
    std::fs::copy(path_of(dir.path(), ID), path_of(dir.path(), &other)).unwrap();
    assert!(read_programs(dir.path(), &other).is_err());
    std::fs::write(path_of(dir.path(), ID), "{").unwrap();
    assert!(read_programs(dir.path(), ID).is_err());
    for id in ["../x", "", "A"] {
        assert!(read_programs(dir.path(), id).is_err());
        let named = ImagePrograms {
            id: id.into(),
            ..found.clone()
        };
        assert!(write_programs(dir.path(), &named).is_err());
    }
}

fn found_loader(answer: &Value, rest: &[u8]) -> bool {
    judged(answer, rest).unwrap().loader
}

/// The glibc is the one the bytes of the library define, and only when it is
/// a library of the architecture.
#[test]
fn the_glibc_of_an_image_is_read_from_its_library() {
    let library = craft(&Craft {
        defines: &["GLIBC_2.2.5", "GLIBC_2.41", "GLIBC_PRIVATE"],
        ..Craft::x86_64_dyn()
    });
    let mut answer = good();
    answer["libc"] = json!({"path": "/lib64/libc.so.6", "size": library.len()});
    // Wherever in the answer it begins.
    for pad in 0..16 {
        answer["pad"] = json!("x".repeat(pad));
        let found = judged(&answer, &library).unwrap();
        assert_eq!(
            found.libc,
            Some(Libc {
                name: "glibc".into(),
                version: "2.41".into()
            }),
            "{pad}"
        );
    }
    let bytes = [format!("{answer}\n").into_bytes(), library.clone()].concat();
    let arm = judge_programs(&ended(&bytes), ID, &[], "aarch64").unwrap();
    assert!(arm.libc.is_none() && !arm.loader && found_loader(&answer, &library));
    // An image without one, or whose library defines no version, has none.
    assert_eq!(judged(&good(), b"").unwrap().libc, None);
    answer["libc"]["size"] = json!(4);
    assert_eq!(judged(&answer, b"text").unwrap().libc, None);
}

/// Each way a toolchain cannot be used is said, and it is not offered.
#[test]
fn a_toolchain_that_cannot_be_used_is_said() {
    let verbose = |release: &str, host: &str| {
        json!({"ran": true, "status": 0,
               "output": format!("rustc\nhost: {host}\nrelease: {release}\n")})
    };
    let linux = "x86_64-unknown-linux-gnu";
    let with = |key: &str, value: Value| {
        let mut answer = good();
        answer["toolchains"][0][key] = value;
        answer
    };
    let top = |key: &str, value: Value| {
        let mut answer = good();
        answer[key] = value;
        answer
    };
    for (answer, why) in [
        (
            with("rustc_says", verbose("1.96.0", linux)),
            "reports 1.96.0",
        ),
        (
            with("rustc_says", verbose("1.970.0", linux)),
            "reports 1.970.0",
        ),
        (
            with("rustc_says", verbose("1.97.0", "aarch64-unknown-linux-gnu")),
            "builds for `aarch64-unknown-linux-gnu`",
        ),
        (
            with("rustc_says", verbose("1.97.0", "x86_64-pc-windows-msvc")),
            "builds for `x86_64-pc-windows-msvc`",
        ),
        (with("rustup", json!(true)), "rustup proxy"),
        (
            with(
                "cargo_says",
                json!({"ran": false, "error": "No such\u{1b}[31m file"}),
            ),
            "does not run in the image (No such\\u{1b}[31m file)",
        ),
        (
            with("rustc_says", json!({"ran": true, "status": 101})),
            "ended with the status 101",
        ),
        (with("cargo_says", json!(null)), "did not report"),
        (top("toolchains", json!([])), "did not report"),
        (top("linkers", json!(["/tmp/cc"])), "no C linker"),
        (
            top(
                "configs",
                json!(["/var/.cargo/config", "/.cargo/config.toml"]),
            ),
            "configuration of Cargo at `/var/.cargo/config`, `/.cargo/config.toml`, which",
        ),
    ] {
        let offer = judged(&answer, b"").unwrap().offer();
        assert!(offer.usable.is_empty(), "{why}: {offer:?}");
        assert_eq!(offer.problems.len(), 1, "{why}: {offer:?}");
        assert!(offer.problems[0].contains(why), "{why}: {offer:?}");
    }
    let bare = judged(&top("certificates", json!([])), b"")
        .unwrap()
        .offer();
    assert_eq!(bare.usable.len(), 1);
    assert!(bare.notes[0].contains("ca-certificates"));
}

/// An image made to mislead: no text of it that is not plain is kept or
/// shown, no place counts that was not asked for, and an answer that is not
/// one is refused whole.
#[test]
fn a_hostile_answer_is_refused_or_cleaned_and_never_panics() {
    let verbose = |text: &str| {
        let mut answer = good();
        answer["toolchains"][0]["rustc_says"]["output"] = json!(text);
        answer
    };
    let long = format!("{}{}", toolchain::tests::RUSTC_VV, "x".repeat(MAX_VERBOSE));
    for text in [
        "host: x86_64-unknown-linux-gnu\nrelease: 1.97.0\u{1b}[2J\n",
        "host: x86_64-unknown-linux-gnu\nrelease: 1.97.0\nx\u{9b}31m\n",
        "host: x86_64-unknown-linux-gnu\nrelease: 1.97.0 and more\n",
        "host: x86_64-unknown-linux-gnu/../x\nrelease: 1.97.0\n",
        "host: x86_64-unknown-linux-gnu\nrelease: 1.97.0\ncommit-hash: \u{202e}\n",
        &long,
        "",
    ] {
        let offer = judged(&verbose(text), b"").unwrap().offer();
        assert!(offer.usable.is_empty(), "{text:?}");
        assert!(
            offer.problems[0]
                .bytes()
                .all(|b| b == b' ' || b.is_ascii_graphic()),
            "{offer:?}"
        );
    }
    let mut names = good();
    names["libraries"] = json!([
        "a/b.so",
        "x\n.so",
        "",
        "l\u{e9}.so",
        "y".repeat(256),
        "ok.so"
    ]);
    names["configs"] = json!(["/etc/passwd", "../.cargo/config"]);
    let found = judged(&names, b"").unwrap();
    assert_eq!(found.libraries, BTreeSet::from(["ok.so".to_owned()]));
    assert!(found.cargo_config.is_empty());

    let mut many = good();
    many["libraries"] = (0..=MAX_LIBRARIES).map(|n| json!(n.to_string())).collect();
    let mut sized = good();
    sized["libc"] = json!({"path": "/x", "size": 5});
    let deep = format!("{}\n", "[".repeat(100_000));
    for bytes in [
        &b""[..],
        b"{\"arch\":\"x86_64\"}",
        b"\n",
        b"{}\n",
        b"\xff\xfe\n",
        deep.as_bytes(),
        format!("noise\n{}\n", good()).as_bytes(),
        format!("{}\nmore", good()).as_bytes(),
        format!("{sized}\nfour").as_bytes(),
        format!("{many}\n").as_bytes(),
    ] {
        let refused = judge_programs(&ended(bytes), ID, &listed("1.97"), "x86_64");
        assert!(refused.is_err(), "{refused:?}");
        assert!(detected(&ended(bytes)).is_err());
    }
    // Whatever byte is changed, the answer is judged or refused.
    let text = format!("{}\n", good()).into_bytes();
    for at in 0..text.len() {
        for set in [0, b'\n', b'"', 0xff] {
            let mut copy = text.clone();
            copy[at] = set;
            let _ = judge_programs(&ended(&copy), ID, &listed("1.97"), "x86_64");
        }
    }
}

/// What is asked: every place the Hub counts on, the configuration above the
/// kind's data included, and bounds that hold the whole of an honest answer.
#[test]
fn what_is_asked_names_every_place() {
    let args = args("/l", &[Path::new(CARGO)], "x86_64");
    assert_eq!(args[..4], ["selftest", "--out", "/l", "--programs"]);
    let has = |flag: &str, path: &str| args.windows(2).any(|w| w == [flag, path]);
    assert!(has("--toolchain", CARGO));
    assert!(has("--library-dir", "/usr/lib/x86_64-linux-gnu"));
    assert!(has("--linker", "/usr/bin/cc"));
    for file in [
        "/.cargo/config",
        "/var/.cargo/config.toml",
        "/var/lib/.cargo/config",
    ] {
        assert!(has("--config", file), "{file}");
    }
    assert_eq!(args.iter().filter(|a| *a == "--config").count(), 6);
    let bounds = bounds(2);
    assert!(bounds.wait >= Duration::from_secs(4 * 10 + 30));
    assert!(bounds.answer_bytes >= 4 * 6 * 65_536 + 8192 * 258 + (16 << 20));
}

#[test]
fn detection_lists_toolchains_and_names_rustups() {
    let mut answer = good();
    answer["toolchains"]
        .as_array_mut()
        .unwrap()
        .push(json!({"cargo": "/usr/local/cargo/bin/cargo", "rustup": true}));
    let (found, rustups) = detected(&ended(format!("{answer}\n").as_bytes())).unwrap();
    assert_eq!(found, [("1.97.0".to_owned(), CARGO.to_owned())]);
    assert_eq!(rustups, ["/usr/local/cargo/bin/cargo"]);
}

/// A time-out, a signal and a start that failed for want of something of the
/// host are no facts of the image; a file that is not there, a status, a
/// proxy and a wrong version are. Only facts are written.
#[test]
fn only_what_is_decided_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let says = |value: Value| {
        let mut answer = good();
        answer["toolchains"][0]["rustc_says"] = value;
        answer
    };
    let mut proxy = good();
    proxy["toolchains"][0]["rustup"] = json!(true);
    let mut late = good();
    (late["libraries_cut"], late["libraries_late"]) = (json!(true), json!(true));
    let other = toolchain::tests::RUSTC_VV.replace("1.97.0", "1.96.0");
    for (answer, decided) in [
        (good(), true),
        (proxy, true),
        (says(json!({"ran": true, "status": 1})), true),
        (
            says(json!({"ran": true, "status": 0, "output": other})),
            true,
        ),
        (says(json!({"ran": false, "error": "No such file"})), true),
        (
            says(json!({"ran": true, "status": null, "undecided": true})),
            false,
        ),
        (says(json!({"ran": true, "status": null})), false),
        (
            says(json!({"ran": false, "error": "10 s", "undecided": true})),
            false,
        ),
        (says(json!(null)), false),
        (late, false),
    ] {
        let found = judged(&answer, b"").unwrap();
        assert_eq!(found.is_decided(), decided, "{answer}");
        assert_eq!(write_programs(dir.path(), &found).is_ok(), decided);
        // One that is not decided is still not offered.
        if !decided && !found.libraries_late {
            assert!(found.offer().usable.is_empty(), "{answer}");
        }
    }
}

/// A line longer than an honest one can be is not read as JSON, and is not
/// called cut short.
#[test]
fn a_line_without_an_end_is_not_parsed() {
    let most = usize::try_from(line_bytes(1)).unwrap();
    let mut long = vec![b' '; most + 1];
    long.extend(format!("{}\n", good()).as_bytes());
    let e = judge_programs(&ended(&long), ID, &listed("1.97"), "x86_64").unwrap_err();
    assert!(e.contains("not the shim's"), "{e}");
    let whole = format!("{}\n", good()).into_bytes();
    let fits = [vec![b' '; most - whole.len()], whole].concat();
    judge_programs(&ended(&fits), ID, &listed("1.97"), "x86_64").unwrap();
}
