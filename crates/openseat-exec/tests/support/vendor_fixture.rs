//! The fixture `rust-vendor`, written by hand: a program with three
//! dependencies in a `vendor` directory, one from crates.io, one from a git
//! source and one from a listed registry. It needs no network and no
//! `cargo vendor`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub const TINYHEX_SUM: &str = "1111111111111111111111111111111111111111111111111111111111111111";
pub const ALTDEP_SUM: &str = "2222222222222222222222222222222222222222222222222222222222222222";
pub const GIT_COMMIT: &str = "3333333333333333333333333333333333333333";
/// On a port no build reaches: a vendored project fetches nothing.
pub const ALT_INDEX: &str = "sparse+https://cargo.example.test:8443/index/";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn krate(vendor: &Path, name: &str, package: Option<&str>) {
    let dir = vendor.join(name);
    write(
        &dir.join("Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
    );
    write(
        &dir.join("src/lib.rs"),
        &format!("pub const NAME: &str = \"{name}\";\n"),
    );
    let package = package.map_or("null".to_owned(), |sum| format!("\"{sum}\""));
    write(
        &dir.join(".cargo-checksum.json"),
        &format!("{{\"files\":{{}},\"package\":{package}}}"),
    );
}

/// Writes the project into `dir` and returns it.
pub fn make_rust_vendor(dir: &Path) -> PathBuf {
    write(
        &dir.join("Cargo.toml"),
        "[package]\nname = \"rust-vendor\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [workspace]\n\n[dependencies]\ntinyhex = \"0.1\"\n\
         gitdep = { git = \"https://git.example.test/gitdep\", rev = \"v1\" }\n\
         altdep = { version = \"0.1\", registry = \"corp\" }\n",
    );
    write(
        &dir.join("src/main.rs"),
        "fn main() {\n    println!(\"{} {} {}\", tinyhex::NAME, gitdep::NAME, altdep::NAME);\n}\n",
    );
    write(
        &dir.join("Cargo.lock"),
        &format!(
            "version = 4\n\n\
             [[package]]\nname = \"altdep\"\nversion = \"0.1.0\"\nsource = \"{ALT_INDEX}\"\nchecksum = \"{ALTDEP_SUM}\"\n\n\
             [[package]]\nname = \"gitdep\"\nversion = \"0.1.0\"\nsource = \"git+https://git.example.test/gitdep?rev=v1#{GIT_COMMIT}\"\n\n\
             [[package]]\nname = \"rust-vendor\"\nversion = \"0.1.0\"\ndependencies = [\n \"altdep\",\n \"gitdep\",\n \"tinyhex\",\n]\n\n\
             [[package]]\nname = \"tinyhex\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{TINYHEX_SUM}\"\n"
        ),
    );
    let vendor = dir.join("vendor");
    krate(&vendor, "tinyhex", Some(TINYHEX_SUM));
    krate(&vendor, "gitdep", None);
    krate(&vendor, "altdep", Some(ALTDEP_SUM));
    dir.to_owned()
}
