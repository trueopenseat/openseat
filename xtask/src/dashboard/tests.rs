use super::build::{check_copies, check_manifest, compare, forget_results, publish};
use super::glue_exports::take_exports;
use super::place::{
    NETWORK_NAMES, Place, command, configurations_above, copy_inputs, may_use, network_command,
    open_elsewhere, open_place, refuse_configuration,
};
use super::tools::{self, Archive, agree, check_components, sha256, unpack};
use super::*;
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

/// An empty directory of this test alone.
pub fn empty(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xtask-dashboard-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn put(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn the_options_that_do_not_go_together_are_refused() {
    let read = |args: &[&str]| Options::read(args.iter().map(|a| (*a).to_owned()));
    assert_eq!(read(&[]).unwrap(), Options::default());
    let both = read(&["--check", "--offline"]).unwrap();
    assert!(both.check && both.offline && !both.here && !both.fetch);
    read(&["--fetch", "--here"]).unwrap();
    for args in [
        &["--fetch", "--check"][..],
        &["--fetch", "--offline"],
        &["--check", "--here"],
        &["--force"],
        &["check"],
    ] {
        assert!(read(args).is_err(), "{args:?}");
    }
}

#[test]
fn the_place_is_refused_when_it_is_a_link_belongs_to_another_or_has_a_cargo_configuration() {
    let base = empty("place");
    let root = base.join("here");
    drop(open_place(&root).unwrap());
    let mode = std::fs::metadata(&root).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);

    symlink(&root, base.join("link")).unwrap();
    let e = open_place(&base.join("link")).unwrap_err();
    assert!(e.contains("is a link"), "{e}");
    put(&base, "file", "");
    assert!(open_place(&base.join("file")).is_err());

    // A test cannot make a directory of somebody else, unless it is root.
    may_use(&root, 1000, 1000, 0o40700).unwrap();
    for (owner, me) in [(1000, 1001), (1000, 0), (0, 1000)] {
        let e = may_use(&root, owner, me, 0o40700).unwrap_err();
        assert!(e.contains("belongs to the user"), "{e}");
        assert!(e.contains(&owner.to_string()), "{e}");
    }
    let e = may_use(&root, 0, 1000, 0o40700).unwrap_err();
    assert!(e.contains("the user root (0)"), "{e}");
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o770)).unwrap();
    let e = open_place(&root).unwrap_err();
    assert!(e.contains("other users may open"), "{e}");
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o700)).unwrap();

    for name in ["src", "cargo", "target"] {
        let dir = root.join(name);
        std::fs::remove_dir_all(&dir).unwrap();
        symlink(&base, &dir).unwrap();
        let e = open_place(&root).unwrap_err();
        assert!(e.contains(name) && e.contains("is a link"), "{e}");
        std::fs::remove_file(&dir).unwrap();
    }

    for file in [
        "here/.cargo/config.toml",
        "here/src/.cargo/config.toml",
        "here/src/dashboard/.cargo/config",
        "here/cargo/config.toml",
    ] {
        put(&base, file, "");
        let e = open_place(&root).unwrap_err();
        let me = rustix::process::geteuid().as_raw().to_string();
        assert!(e.contains(file) && e.contains(&me), "{file}: {e}");
        std::fs::remove_file(base.join(file)).unwrap();
    }
    // One above is not read, because our Cargo runs in `/`: a word is enough.
    assert_eq!(configurations_above(&root), Vec::<String>::new());
    put(&base, ".cargo/config.toml", "");
    let above = configurations_above(&root);
    assert!(above.len() == 1 && above[0].contains(".cargo/config.toml"));
    drop(open_place(&root).unwrap());
    let place = open_elsewhere(&root).unwrap();
    put(&root, "cargo/config.toml", "");
    assert!(refuse_configuration(&place).is_err());
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn two_builds_wait_for_each_other() {
    let root = empty("lock").join("here");
    let first = open_place(&root).unwrap();
    let (say, hear) = mpsc::channel();
    let second = std::thread::spawn({
        let root = root.clone();
        move || {
            let place = open_place(&root).unwrap();
            say.send(()).unwrap();
            drop(place);
        }
    });
    assert!(hear.recv_timeout(Duration::from_millis(300)).is_err());
    drop(first);
    hear.recv_timeout(Duration::from_secs(30)).unwrap();
    second.join().unwrap();
    std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
}

/// A repository with every input, and with things that are none.
fn small_repository(root: &Path) {
    for file in [
        "Cargo.toml",
        "rust-toolchain.toml",
        "crates/openseat-types/Cargo.toml",
        "crates/openseat-types/src/lib.rs",
        "crates/openseat-hub/src/lib.rs",
        "dashboard/Cargo.toml",
        "dashboard/Cargo.lock",
        "dashboard/rust-toolchain.toml",
        "dashboard/tools.toml",
        "dashboard/core/src/lib.rs",
        "dashboard/app/src/lib.rs",
        "dashboard/app/src/kit/table.rs",
        "dashboard/static/rust.html",
        "dashboard/static/theme-init.js",
        "dashboard/static/app.css",
        "dashboard/src/main.ts",
        "dashboard/package.json",
        ".cargo/config.toml",
    ] {
        put(root, file, file);
    }
}

#[test]
fn the_copy_holds_the_inputs_and_forgets_what_is_gone() {
    let base = empty("copy");
    let repo = base.join("repo");
    small_repository(&repo);
    let place = open_place(&base.join("here")).unwrap();
    let files = copy_inputs(&repo, &place).unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.to_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "Cargo.toml",
            "crates/openseat-types/Cargo.toml",
            "crates/openseat-types/src/lib.rs",
            "dashboard/Cargo.lock",
            "dashboard/Cargo.toml",
            "dashboard/app/src/kit/table.rs",
            "dashboard/app/src/lib.rs",
            "dashboard/core/src/lib.rs",
            "dashboard/rust-toolchain.toml",
            "dashboard/static/rust.html",
            "dashboard/static/theme-init.js",
            "dashboard/tools.toml",
            "rust-toolchain.toml",
        ]
    );
    let there = |place: &Place| {
        let mut found = BTreeMap::new();
        let mut dirs = vec![place.sources()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() && !path.is_symlink() {
                    dirs.push(path);
                } else {
                    let name = path.strip_prefix(place.sources()).unwrap().to_owned();
                    found.insert(name, std::fs::read_to_string(path).unwrap());
                }
            }
        }
        found
    };
    assert_eq!(there(&place).into_keys().collect::<Vec<_>>(), files);

    // What changed is copied, what is the same is left alone, and what is gone
    // or came from elsewhere is removed.
    let kept = place.sources().join("dashboard/core/src/lib.rs");
    let before = std::fs::metadata(&kept).unwrap().modified().unwrap();
    put(&repo, "dashboard/app/src/lib.rs", "changed");
    std::fs::remove_dir_all(repo.join("dashboard/app/src/kit")).unwrap();
    put(&place.sources(), "dashboard/app/build.rs", "fn main() {}");
    put(&place.sources(), "dashboard/other/src/lib.rs", "");
    std::fs::remove_file(place.sources().join("Cargo.toml")).unwrap();
    symlink(repo.join("Cargo.toml"), place.sources().join("Cargo.toml")).unwrap();
    symlink(&repo, place.sources().join("dashboard/static/all")).unwrap();
    let files = copy_inputs(&repo, &place).unwrap();
    let now = there(&place);
    assert_eq!(now.keys().cloned().collect::<Vec<_>>(), files);
    assert!(!now.contains_key(Path::new("dashboard/app/src/kit/table.rs")));
    assert_eq!(now[Path::new("dashboard/app/src/lib.rs")], "changed");
    assert!(!place.sources().join("Cargo.toml").is_symlink());
    assert_eq!(
        std::fs::metadata(&kept).unwrap().modified().unwrap(),
        before
    );
    assert!(repo.join("dashboard/src/main.ts").is_file());

    // A link could bring in what is not in the repository.
    symlink("/etc/hostname", repo.join("dashboard/app/src/host.rs")).unwrap();
    let e = copy_inputs(&repo, &place).unwrap_err();
    assert!(e.contains("host.rs is a link"), "{e}");
    std::fs::remove_file(repo.join("dashboard/app/src/host.rs")).unwrap();
    std::fs::rename(repo.join("dashboard/static"), base.join("static")).unwrap();
    symlink(base.join("static"), repo.join("dashboard/static")).unwrap();
    let e = copy_inputs(&repo, &place).unwrap_err();
    assert!(e.contains("static is a link"), "{e}");
    std::fs::remove_file(repo.join("dashboard/static")).unwrap();
    std::fs::rename(base.join("static"), repo.join("dashboard/static")).unwrap();
    std::fs::remove_file(repo.join("dashboard/Cargo.lock")).unwrap();
    let e = copy_inputs(&repo, &place).unwrap_err();
    assert!(e.contains("Cargo.lock"), "{e}");
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn the_childs_environment_has_only_the_names_listed() {
    const INSIDE: &str = "XTASK_DASHBOARD_ENVIRONMENT";
    const OURS: [&str; 7] = [
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "HOME",
        "LC_ALL",
        "PATH",
        "RUSTUP_HOME",
        "TZ",
    ];
    // The test runs itself again, as a caller that has set everything.
    if let Some(base) = std::env::var_os(INSIDE) {
        let place = open_place(&Path::new(&base).join("here")).unwrap();
        for (name, mut env) in [
            ("build", command(&place, "env")),
            ("fetch", network_command(&place, "env")),
        ] {
            let out = env.output().unwrap();
            assert!(out.status.success());
            std::fs::write(Path::new(&base).join(name), out.stdout).unwrap();
        }
        return;
    }
    let base = empty("environment");
    let bad = [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTUP_TOOLCHAIN",
        "RUSTUP_DIST_SERVER",
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "CARGO_PROFILE_RELEASE_LTO",
        "CARGO_HTTP_CHECK_REVOKE",
        "GIT_SSL_NO_VERIFY",
        "NODE_TLS_REJECT_UNAUTHORIZED",
        "SOURCE_DATE_EPOCH",
        "TZ",
    ];
    assert!(!NETWORK_NAMES.iter().any(|name| bad.contains(name)));
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--quiet"])
        .arg("dashboard::tests::the_childs_environment_has_only_the_names_listed")
        .envs(bad.iter().map(|name| (name, "of the caller")))
        .envs(NETWORK_NAMES.iter().map(|name| (name, "network")))
        .env(INSIDE, &base)
        .status()
        .unwrap();
    assert!(status.success());
    let read = |name: &str| -> BTreeMap<String, String> {
        std::fs::read_to_string(base.join(name))
            .unwrap()
            .lines()
            .map(|line| line.split_once('=').unwrap())
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    };
    let build = read("build");
    assert_eq!(build.keys().collect::<Vec<_>>(), OURS);
    assert!(!build.values().any(|v| v == "of the caller"), "{build:?}");
    let fetch = read("fetch");
    let mut want: Vec<&str> = OURS.iter().chain(NETWORK_NAMES).copied().collect();
    want.sort_unstable();
    assert_eq!(fetch.keys().collect::<Vec<_>>(), want);
    assert!(!fetch.values().any(|v| v == "of the caller"), "{fetch:?}");
    std::fs::remove_dir_all(base).unwrap();
}

/// The glue of the committed file, as `wasm-bindgen` wrote it.
fn real_glue() -> (String, String) {
    let repo = repository().unwrap();
    let served = std::fs::read_to_string(repo.join(COMMITTED).join("app.js")).unwrap();
    let start = std::fs::read_to_string(repo.join("dashboard/app/src/start.js")).unwrap();
    let taken = served.strip_suffix(&start).expect("the start is last");
    let glue = taken
        .lines()
        .map(|line| match line.strip_prefix("class ") {
            Some(_) => format!("export {line}\n"),
            None => format!("{line}\n"),
        })
        .collect::<String>()
        + "export { initSync, __wbg_init as default };\n";
    (glue, taken.to_owned())
}

#[test]
fn the_exports_are_taken_only_from_the_text_we_expect() {
    let (glue, taken) = real_glue();
    assert_eq!(glue.matches("\nexport class ").count(), 2);
    assert!(glue.starts_with("export class "));
    assert_eq!(take_exports(&glue).unwrap(), taken);
    let exports: Vec<&str> = taken.lines().filter(|l| l.starts_with("export")).collect();
    assert_eq!(exports, ["export function start() {"]);

    let last = "export { initSync, __wbg_init as default };";
    let class = "export class IntoUnderlyingSink {";
    for (what, changed) in [
        (
            "a fourth class",
            glue.replace(class, &format!("export class More {{\n}}\n{class}")),
        ),
        (
            "a renamed class",
            glue.replace(class, "export class IntoUnderlyingDrain {"),
        ),
        (
            "a class that is gone",
            glue.replace(class, "class IntoUnderlyingSink {"),
        ),
        (
            "a class twice",
            glue.replace(class, &format!("{class}\n}}\n{class}")),
        ),
        (
            "another last line",
            glue.replace(last, "export { __wbg_init as default };"),
        ),
        (
            "the last line twice",
            glue.replace(last, &format!("{last}\n{last}")),
        ),
        ("no last line", glue.replace(last, "")),
        (
            "code after it",
            glue.replace(last, &format!("{last}\nstart();")),
        ),
        (
            "another function",
            glue.replace(last, &format!("export function more() {{}}\n{last}")),
        ),
        (
            "an export in a line",
            glue.replace(last, &format!("let a; export {{ a }};\n{last}")),
        ),
        (
            "no start",
            glue.replace("export function start() {", "function start() {"),
        ),
        (
            "an export behind a comment that ended early",
            glue.replace(
                "export function start() {",
                "/**\n * */ export let a; /*\n */\nexport function start() {",
            ),
        ),
        ("nothing", String::new()),
    ] {
        assert_ne!(changed, glue, "{what}");
        assert!(take_exports(&changed).is_err(), "{what}");
    }
}

#[test]
fn the_toolchain_the_crate_and_the_tool_agree() {
    let repo = repository().unwrap();
    let pins = tools::pins(&repo).unwrap();
    for platform in ["x86_64-linux", "aarch64-linux", "aarch64-macos"] {
        for (tool, version) in [
            ("wasm-bindgen", &pins.wasm_bindgen),
            ("binaryen", &pins.binaryen),
        ] {
            let archive = tools::archive(&pins, tool, platform).unwrap();
            assert!(archive.url.contains(version.as_str()), "{archive:?}");
        }
    }
    let read = |file: &str| -> String { std::fs::read_to_string(repo.join(file)).unwrap() };
    let (root, ours, lock, tools) = (
        read("rust-toolchain.toml"),
        read("dashboard/rust-toolchain.toml"),
        read("dashboard/Cargo.lock"),
        read("dashboard/tools.toml"),
    );
    let try_with = |root: &str, ours: &str, lock: &str, tools: &str| {
        let parse = |text: &str| text.parse::<toml::Table>().unwrap();
        agree(&parse(root), &parse(ours), &parse(lock), parse(tools)).map(|_| ())
    };
    try_with(&root, &ours, &lock, &tools).unwrap();
    let (channel, tool) = (pins.channel.as_str(), pins.wasm_bindgen.as_str());
    let e = try_with(&root.replace(channel, "1.0.0"), &ours, &lock, &tools).unwrap_err();
    assert!(e.contains("rust-toolchain.toml"), "{e}");
    let other = format!("name = \"wasm-bindgen\"\nversion = \"{tool}\"");
    assert!(lock.contains(&other));
    let changed = lock.replace(&other, "name = \"wasm-bindgen\"\nversion = \"0.2.1\"");
    let e = try_with(&root, &ours, &changed, &tools).unwrap_err();
    assert!(e.contains("0.2.1"), "{e}");
    let changed = tools.replace(&format!("version = \"{tool}\""), "version = \"0.2.1\"");
    assert!(try_with(&root, &ours, &lock, &changed).is_err());
    // Two of the crate would need two tools.
    let two = format!("{lock}\n[[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.1\"\n");
    assert!(try_with(&root, &ours, &two, &tools).is_err());
}

#[test]
fn a_toolchain_with_another_part_is_refused() {
    let name = "1.97.0-x86_64-unknown-linux-gnu";
    let parts = "rust-std-wasm32-unknown-unknown\nrustc-x86_64-unknown-linux-gnu\n\
                 cargo-x86_64-unknown-linux-gnu\nrust-std-x86_64-unknown-linux-gnu\n";
    check_components(parts, name).unwrap();
    for other in [
        format!("{parts}rust-src\n"),
        parts.replace("rust-std-wasm32-unknown-unknown\n", ""),
        String::new(),
    ] {
        assert!(check_components(&other, name).is_err(), "{other}");
    }
}

#[test]
fn a_tool_with_another_checksum_is_not_unpacked() {
    let base = empty("tool");
    let place = open_place(&base.join("here")).unwrap();
    put(&base, "made/tool-1/bin/tool", "the tool");
    put(&base, "made/tool-1/README", "more");
    let file = base.join("tool.tar.gz");
    let made = Command::new("tar")
        .arg("-czf")
        .arg(&file)
        .arg("-C")
        .arg(base.join("made"))
        // Files of another user, which only root would keep as such.
        .args(if cfg!(target_os = "linux") {
            &["--owner=12345", "--group=12345", "tool-1"][..]
        } else {
            &["tool-1"]
        })
        .status()
        .unwrap();
    assert!(made.success());
    let bytes = std::fs::read(&file).unwrap();
    let good = Archive {
        url: "https://tools.test/tool-1.tar.gz".to_owned(),
        sha256: sha256(&bytes),
        bytes: bytes.len() as u64,
        members: vec!["tool-1/bin/tool".to_owned()],
    };
    for bad in [
        Archive {
            sha256: sha256(b"another"),
            ..good.clone()
        },
        Archive {
            bytes: good.bytes + 1,
            ..good.clone()
        },
    ] {
        std::fs::write(&file, &bytes).unwrap();
        let e = unpack(&place, &file, &bad).unwrap_err();
        assert!(e.contains(&good.sha256) && e.contains(&bad.sha256), "{e}");
        assert_eq!(std::fs::read_dir(place.tools()).unwrap().count(), 0);
        assert!(!file.exists(), "the refused archive stayed");
        assert!(tools::program(&place, &bad).is_err());
    }
    std::fs::write(&file, &bytes).unwrap();
    unpack(&place, &file, &good).unwrap();
    let program = tools::program(&place, &good).unwrap();
    assert_eq!(std::fs::read_to_string(&program).unwrap(), "the tool");
    let owner = std::fs::metadata(&program).unwrap().uid();
    assert_eq!(owner, rustix::process::geteuid().as_raw());
    // Only the members that are named.
    assert!(!program.ancestors().nth(2).unwrap().join("README").exists());
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn compare_names_a_changed_a_missing_and_an_extra_file() {
    let base = empty("compare");
    let (built, committed) = (base.join("built"), base.join("committed"));
    for name in ["app.js", "app.wasm", "index.html"] {
        put(&built, name, name);
    }
    let all = compare(&built, &committed).unwrap_err();
    assert_eq!(all.len(), 3, "{all:?}");
    publish(&built, &committed).unwrap();
    compare(&built, &committed).unwrap();

    put(&committed, "app.wasm", "app.wasn");
    std::fs::remove_file(committed.join("app.js")).unwrap();
    put(&committed, "old.js", "");
    let problems = compare(&built, &committed).unwrap_err();
    assert_eq!(
        problems,
        [
            "app.js is missing",
            "app.wasm differs",
            "old.js is not made by the build"
        ]
    );
    // The same bytes behind a link are not the committed file.
    publish(&built, &committed).unwrap();
    compare(&built, &committed).unwrap();
    std::fs::remove_file(committed.join("app.js")).unwrap();
    symlink(built.join("app.js"), committed.join("app.js")).unwrap();
    assert_eq!(compare(&built, &committed).unwrap_err(), ["app.js differs"]);
    // Nothing is written through a link.
    let outside = base.join("outside");
    std::fs::write(&outside, "kept").unwrap();
    std::fs::remove_file(committed.join("app.js")).unwrap();
    symlink(&outside, committed.join("app.js")).unwrap();
    publish(&built, &committed).unwrap();
    compare(&built, &committed).unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept");
    symlink(&committed, base.join("link")).unwrap();
    assert!(publish(&built, &base.join("link")).is_err());

    let nothing = base.join("nothing");
    std::fs::create_dir(&nothing).unwrap();
    assert!(compare(&nothing, &nothing).is_err());
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn the_committed_files_are_those_of_their_manifest() {
    let repo = repository().unwrap();
    assert_eq!(check(&repo), Vec::<String>::new());
    let pins = tools::pins(&repo).unwrap();
    let dir = empty("manifest");
    let fresh = || publish(&repo.join(COMMITTED), &dir).unwrap();
    let change = |name: &str, from: &str, to: &str| {
        let text = std::fs::read_to_string(dir.join(name)).unwrap();
        assert!(text.contains(from), "{name}: {from}");
        std::fs::write(dir.join(name), text.replacen(from, to, 1)).unwrap();
    };
    let says = |what: &str| {
        let problems = check_manifest(&dir, &pins).join("\n");
        assert!(problems.contains(what), "{what}: {problems}");
    };
    fresh();
    assert_eq!(check_manifest(&dir, &pins), Vec::<String>::new());
    change("manifest.toml", "place = \"one\"", "place = \"elsewhere\"");
    says("not built in the one place");
    fresh();
    change("app.js", "start()", "start( )");
    says("app.js is not the file");
    fresh();
    let tool = format!("wasm-bindgen = \"{}\"", pins.wasm_bindgen);
    change("manifest.toml", &tool, "wasm-bindgen = \"0.2.1\"");
    says("not built with wasm-bindgen");
    fresh();
    put(&dir, "more.js", "");
    says("more.js");
    fresh();
    std::fs::remove_file(dir.join("manifest.toml")).unwrap();
    says("manifest.toml");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_build_that_makes_no_module_does_not_find_the_last_one() {
    let base = empty("stale");
    let place = open_place(&base.join("here")).unwrap();
    let module = "wasm32-unknown-unknown/release/dashboard_app.wasm";
    for all in [false, true] {
        put(&place.target(), module, "of the last build");
        put(&place.target(), "release/deps/kept", "");
        forget_results(&place, all).unwrap();
        assert!(!place.target().join(module).exists());
        assert_eq!(place.target().join("release/deps/kept").exists(), !all);
        // Nothing to forget is no error.
        forget_results(&place, all).unwrap();
        assert!(place.target().is_dir());
    }
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn the_copied_files_are_compared_with_their_sources_without_a_build() {
    let base = empty("copies");
    let repo = repository().unwrap();
    let files = [
        "dashboard/static/rust.html",
        "dashboard/static/theme-init.js",
        "dashboard/app/src/start.js",
    ];
    for file in files {
        put(
            &base,
            file,
            &std::fs::read_to_string(repo.join(file)).unwrap(),
        );
    }
    publish(&repo.join(COMMITTED), &base.join(COMMITTED)).unwrap();
    assert_eq!(check_copies(&base), Vec::<String>::new());
    for file in files {
        let text = std::fs::read_to_string(base.join(file)).unwrap();
        put(&base, file, &format!("{text} "));
        let problems = check_copies(&base);
        assert!(
            problems.len() == 1 && problems[0].contains(file),
            "{problems:?}"
        );
        put(&base, file, "");
        assert_eq!(check_copies(&base).len(), 1, "{file} is empty");
        put(&base, file, &text);
    }
    std::fs::remove_dir_all(base).unwrap();
}

fn toml_of(file: &str) -> toml::Table {
    let text = std::fs::read_to_string(repository().unwrap().join(file)).unwrap();
    text.parse().unwrap()
}

#[test]
fn the_policy_of_the_dashboards_crates_is_the_roots_with_one_target_and_one_exception() {
    let (mut want, ours) = (toml_of("deny.toml"), toml_of("dashboard/deny.toml"));
    want["graph"]["targets"]
        .as_array_mut()
        .unwrap()
        .push("wasm32-unknown-unknown".into());
    let exception: toml::Table = "exceptions = [{ allow = [\"CC0-1.0\"], crate = \"base16\" }]"
        .parse()
        .unwrap();
    // Exceptions of the root would be the dashboard's as well.
    let licenses = want["licenses"].as_table_mut().unwrap();
    let all = licenses
        .entry("exceptions")
        .or_insert_with(|| toml::Value::Array(Vec::new()));
    let more = exception["exceptions"].as_array().unwrap().clone();
    all.as_array_mut().unwrap().extend(more);
    assert_eq!(ours, want);
}

#[test]
fn the_themes_script_is_the_release_the_record_names() {
    let record = toml_of("dashboard/static/theme.toml");
    let script = repository().unwrap().join("dashboard/static/theme-init.js");
    assert_eq!(
        record["sha256"]["theme-init.js"].as_str(),
        Some(sha256(&std::fs::read(script).unwrap()).as_str())
    );
}
