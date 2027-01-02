//! A trial of Cargo itself: what it compiles again when a `target` directory
//! is moved into another build's scratch.
//!
//! The reuse of `target` between builds rests on this. Cargo compiles only
//! the project again when two things hold: every build sees its scratch at
//! the same path, and the files of the dependencies keep their times. The
//! tests pin that, and what happens when one of the two does not hold. They
//! fail if a release of Cargo behaves otherwise. They print both times and
//! every `Compiling` line (`--nocapture`).
//!
//! The one path is made by moving directories, not by a mount: Cargo sees
//! the same.

#[path = "support/toolchain.rs"]
mod toolchain;

use openseat_exec::backend::{EnvironmentSpec, Interpreter};
use openseat_exec::env::rust_cargo::{CargoConfig, Scratch, cargo_config, compile_job};
use openseat_exec::env::{BuildSettings, EnvBuilder};
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

const SUM: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A crate of a registry as it lies in a directory source.
fn krate(store: &Path, name: &str, manifest: &str, files: &[(&str, &str)]) {
    let dir = store.join(name);
    write(
        &dir.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{manifest}"
        ),
    );
    for (path, text) in files {
        write(&dir.join(path), text);
    }
    write(
        &dir.join(".cargo-checksum.json"),
        &format!("{{\"files\":{{}},\"package\":\"{SUM}\"}}"),
    );
}

/// Three small crates: a library, a macro, and one whose build script writes
/// to `OUT_DIR` and names a file it depends on, as most build scripts do.
fn crates(store: &Path) {
    krate(
        store,
        "plainlib",
        "",
        &[("src/lib.rs", "pub const NAME: &str = \"plain\";\n")],
    );
    krate(
        store,
        "maclib",
        "\n[lib]\nproc-macro = true\n",
        &[(
            "src/lib.rs",
            "use proc_macro::TokenStream;\n#[proc_macro]\npub fn name(_: TokenStream) -> TokenStream {\n    \"\\\"macro\\\"\".parse().unwrap()\n}\n",
        )],
    );
    krate(
        store,
        "genlib",
        "",
        &[
            (
                "build.rs",
                "fn main() {\n    println!(\"cargo::rerun-if-changed=build.rs\");\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    std::fs::write(format!(\"{out}/made.rs\"), \"pub const NAME: &str = \\\"made\\\";\\n\").unwrap();\n}\n",
            ),
            (
                "src/lib.rs",
                "include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));\n",
            ),
        ],
    );
}

const MAIN: &str = "fn main() {\n    println!(\"A {} {} {}\", plainlib::NAME, maclib::name!(), genlib::NAME);\n}\n";

/// The project, without its crates.
fn project(dir: &Path) {
    write(
        &dir.join("Cargo.toml"),
        "[package]\nname = \"trial\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n\n\
         [dependencies]\ngenlib = \"0.1\"\nmaclib = \"0.1\"\nplainlib = \"0.1\"\n",
    );
    write(&dir.join("src/main.rs"), MAIN);
    let package = |name: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{SUM}\"\n\n"
        )
    };
    write(
        &dir.join("Cargo.lock"),
        &format!(
            "version = 4\n\n{}{}{}[[package]]\nname = \"trial\"\nversion = \"0.1.0\"\ndependencies = [\n \"genlib\",\n \"maclib\",\n \"plainlib\",\n]\n",
            package("genlib"),
            package("maclib"),
            package("plainlib")
        ),
    );
}

/// The times of a copy.
#[derive(Clone, Copy, PartialEq)]
enum Times {
    /// Every file is as new as the copy, as in the copy of a build's source.
    New,
    Kept,
}

fn set_time(file: &Path, time: SystemTime) {
    let file = std::fs::File::options().write(true).open(file).unwrap();
    file.set_modified(time).unwrap();
}

fn copy(from: &Path, to: &Path, times: Times) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target, times);
        } else {
            std::fs::write(&target, std::fs::read(entry.path()).unwrap()).unwrap();
            if times == Times::Kept {
                set_time(&target, entry.metadata().unwrap().modified().unwrap());
            }
        }
    }
}

/// Makes every file with a second hard link a copy that keeps its mode and
/// its time; how many there were.
fn unlink(dir: &Path) -> u64 {
    let mut made = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let found = std::fs::symlink_metadata(&path).unwrap();
        if found.is_dir() {
            made += unlink(&path);
        } else if found.is_file() && found.nlink() > 1 {
            let beside = path.with_extension("copied");
            std::fs::copy(&path, &beside).unwrap();
            set_time(&beside, found.modified().unwrap());
            std::fs::rename(&beside, &path).unwrap();
            made += 1;
        }
    }
    made
}

struct Trial {
    tmp: tempfile::TempDir,
    bundle: PathBuf,
    settings: BuildSettings,
    spec: EnvironmentSpec,
}

struct Built {
    compiled: Vec<String>,
    said: String,
    took: Duration,
}

impl Trial {
    fn new(test: &str) -> Option<Trial> {
        let toolchain = toolchain::toolchain_or_skip(test)?;
        println!("{test}: Rust {}", toolchain.release);
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        project(&bundle);
        crates(&bundle.join("vendor"));
        let settings = BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            ..BuildSettings::default()
        };
        let layout = Layout::new(tmp.path().join("data"), tmp.path().join("run"));
        let plan = EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: None,
            bin: "trial".into(),
            features: Vec::new(),
            default_features: true,
            profile: "release".into(),
            rust: None,
            vendor: Some("vendor".into()),
        };
        let spec = EnvBuilder::new(layout, settings.clone())
            .plan(&plan, &bundle, SpaceId::new())
            .unwrap();
        Some(Trial {
            tmp,
            bundle,
            settings,
            spec,
        })
    }

    fn scratch(&self, name: &str) -> Scratch {
        Scratch::of(&self.tmp.path().join("builds").join(name))
    }

    /// One build, with the command and the variables of `compile_job`.
    fn build(&self, at: &Scratch, store: &Path) -> Built {
        for dir in ["home", "tmp", "cargo-home", "target"] {
            std::fs::create_dir_all(at.root.join(dir)).unwrap();
        }
        let config = cargo_config(&CargoConfig {
            cargo_repository: &self.settings.cargo_repository,
            vendor: store.to_str(),
            offline: true,
            ..CargoConfig::default()
        });
        std::fs::write(at.cargo_home.join("config.toml"), config).unwrap();
        let job = compile_job(&self.spec, at, &self.settings, Path::new("/dev/null"), 2).unwrap();
        let started = Instant::now();
        let output = Command::new(&job.steps[0].program)
            .args(&job.steps[0].args)
            .env_clear()
            .envs(&job.env)
            .current_dir(&job.workdir)
            .output()
            .unwrap();
        let took = started.elapsed();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        let run = Command::new(at.target.join("release/trial"))
            .output()
            .unwrap();
        Built {
            compiled: log
                .lines()
                .filter(|line| line.trim_start().starts_with("Compiling "))
                .map(|line| line.trim().to_owned())
                .collect(),
            said: String::from_utf8(run.stdout).unwrap().trim().to_owned(),
            took,
        }
    }

    /// The project's copy and, at `store`, the one of its crates.
    fn lay_out(&self, at: &Scratch, store: &Path, times: Times) {
        for name in ["Cargo.toml", "Cargo.lock", "src/main.rs"] {
            let text = std::fs::read_to_string(self.bundle.join(name)).unwrap();
            write(&at.project.join(name), &text);
        }
        copy(&self.bundle.join("vendor"), store, times);
    }

    /// Two builds, the second with the `target` directory of the first and
    /// one byte of `src/main.rs` changed. Each is a scratch directory's name
    /// and the place of the crates in it.
    fn two(&self, first: (&str, &str), second: (&str, &str), times: Times) -> (Built, Built) {
        let (a, b) = (self.scratch(first.0), self.scratch(second.0));
        let store = a.root.join(first.1);
        self.lay_out(&a, &store, times);
        let one = self.build(&a, &store);
        // Away and back: nothing else of the first scratch is left.
        let kept = self.tmp.path().join("kept");
        std::fs::rename(&a.target, &kept).unwrap();
        assert!(unlink(&kept) > 0, "Cargo made no hard link");
        std::fs::remove_dir_all(&a.root).unwrap();
        std::fs::create_dir_all(&b.root).unwrap();
        std::fs::rename(&kept, &b.target).unwrap();

        let changed = MAIN.replace("\"A ", "\"B ");
        write(&self.bundle.join("src/main.rs"), &changed);
        let store = b.root.join(second.1);
        self.lay_out(&b, &store, times);
        let two = self.build(&b, &store);
        for (name, built) in [("first", &one), ("second", &two)] {
            println!(
                "{name}: {} ms, {:?}",
                built.took.as_millis(),
                built.compiled
            );
        }
        assert_eq!(one.packages(), ["genlib", "maclib", "plainlib", "trial"]);
        assert_eq!(one.said, "A plain macro made");
        (one, two)
    }
}

impl Built {
    /// The packages that were compiled, in order of their names.
    fn packages(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .compiled
            .iter()
            .map(|line| line.split_whitespace().nth(1).unwrap())
            .collect();
        names.sort_unstable();
        names
    }
}

#[test]
fn a_moved_target_directory_compiles_only_what_changed() {
    let Some(t) = Trial::new("a_moved_target_directory_compiles_only_what_changed") else {
        return;
    };
    let at = ("build", "project/vendor");
    let (_, second) = t.two(at, at, Times::Kept);
    assert_eq!(second.packages(), ["trial"]);
    assert_eq!(second.said, "B plain macro made");
}

#[test]
fn the_same_with_a_directory_source_beside_the_project() {
    let Some(t) = Trial::new("the_same_with_a_directory_source_beside_the_project") else {
        return;
    };
    let at = ("build", "store");
    let (_, second) = t.two(at, at, Times::Kept);
    assert_eq!(second.packages(), ["trial"]);
    assert_eq!(second.said, "B plain macro made");
}

/// The path of a crate's source is part of what Cargo compares, in the
/// project's directory and beside it.
#[test]
fn crates_at_another_path_are_all_compiled_again() {
    let Some(t) = Trial::new("crates_at_another_path_are_all_compiled_again") else {
        return;
    };
    for (first, second) in [
        // Another scratch.
        (("a", "project/vendor"), ("b", "project/vendor")),
        (("a", "store"), ("b", "store")),
        // One scratch, and the crates at another place in it.
        (("build", "cargo-home/registry/src"), ("build", "store")),
    ] {
        write(&t.bundle.join("src/main.rs"), MAIN);
        let (_, built) = t.two(first, second, Times::Kept);
        assert_eq!(built.packages(), ["genlib", "maclib", "plainlib", "trial"]);
        assert_eq!(built.said, "B plain macro made");
        for name in [first.0, second.0] {
            let _ = std::fs::remove_dir_all(t.scratch(name).root);
        }
    }
}

/// A build script that names a file runs again when the file is newer than
/// its last run, and its crate is compiled again.
#[test]
fn crates_with_new_times_run_their_build_scripts_again() {
    let Some(t) = Trial::new("crates_with_new_times_run_their_build_scripts_again") else {
        return;
    };
    let at = ("build", "project/vendor");
    let (_, second) = t.two(at, at, Times::New);
    assert_eq!(second.packages(), ["genlib", "trial"]);
    assert_eq!(second.said, "B plain macro made");
}

/// Cargo takes a crate of a directory source for unchanged while its version
/// and its checksum are: an edited one is not compiled again. So whoever
/// keeps a `target` must not use it with other vendored sources.
#[test]
fn an_edited_vendored_crate_is_not_seen() {
    let Some(t) = Trial::new("an_edited_vendored_crate_is_not_seen") else {
        return;
    };
    let at = t.scratch("build");
    let store = at.project.join("vendor");
    t.lay_out(&at, &store, Times::New);
    assert_eq!(t.build(&at, &store).said, "A plain macro made");
    write(
        &store.join("plainlib/src/lib.rs"),
        "pub const NAME: &str = \"edited\";\n",
    );
    let second = t.build(&at, &store);
    println!("second: {:?}, {}", second.compiled, second.said);
    assert_eq!(second.packages(), Vec::<&str>::new());
    assert_eq!(second.said, "A plain macro made");
}
