//! Rust toolchains the operator lists in `[[interpreters.rust]]` (RS2).
//!
//! A toolchain is named by its own `cargo`, with `rustc` beside it. A rustup
//! proxy is refused: it is one program under many names, and it would fetch
//! and choose a toolchain when it runs, which a build must never do.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What `cargo -V` and `rustc -vV` say about a listed toolchain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toolchain {
    /// The version text the operator listed. `probe` leaves it empty; the
    /// caller that knows the entry fills it.
    pub listed: String,
    pub cargo: PathBuf,
    pub rustc: PathBuf,
    /// The directory a build unit is shown: see [`toolchain_root`].
    pub root: PathBuf,
    /// The `release:` line of `rustc -vV`.
    pub release: String,
    /// The `commit-hash:` line.
    pub commit: String,
    /// The `host:` line.
    pub host: String,
    /// The whole output of `rustc -vV`.
    pub verbose: String,
}

/// The directory above `bin` for a `cargo` in a `bin` directory, else its
/// directory: for `/opt/rust/1.97.0/bin/cargo`, `/opt/rust/1.97.0`; for
/// `/usr/bin/cargo`, `/usr`.
pub fn toolchain_root(cargo: &Path) -> PathBuf {
    let dir = cargo.parent().unwrap_or_else(|| Path::new("/"));
    if dir.file_name().is_some_and(|n| n == "bin") {
        dir.parent().unwrap_or(dir).to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

/// Whether `cargo` is a rustup proxy. A rustup home's `bin` holds one
/// program under many names (`cargo`, `rustc`, `rustup`); a toolchain's
/// `bin` does not.
pub fn is_rustup_proxy(cargo: &Path) -> bool {
    if let Ok(real) = std::fs::canonicalize(cargo)
        && real
            .file_name()
            .is_some_and(|n| n == "rustup" || n == "rustup-init")
    {
        return true;
    }
    let rustc = cargo.with_file_name("rustc");
    let (Ok(a), Ok(b)) = (std::fs::metadata(cargo), std::fs::metadata(&rustc)) else {
        return false;
    };
    if a.dev() == b.dev() && a.ino() == b.ino() {
        return true;
    }
    a.len() == b.len() && sha256_of(cargo).is_some_and(|x| Some(x) == sha256_of(&rustc))
}

fn sha256_of(path: &Path) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).ok()?;
    Some(hash.finalize().into())
}

/// Ask a toolchain what it is, by its own programs, with an empty
/// environment.
pub fn probe(cargo: &Path) -> Result<Toolchain, String> {
    if is_rustup_proxy(cargo) {
        return Err(format!(
            "{} is a rustup proxy, not a toolchain's own cargo; name <toolchain>/bin/cargo",
            cargo.display()
        ));
    }
    let rustc = cargo.with_file_name("rustc");
    let cargo_says = run(cargo, &["-V"])?;
    if !cargo_says.starts_with("cargo ") {
        return Err(format!("{} -V does not say `cargo`", cargo.display()));
    }
    let verbose = run(&rustc, &["-vV"])?;
    let line = |name: &str| {
        verbose
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .map(|v| v.trim().to_owned())
    };
    let release = line("release:")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{} -vV gives no release line", rustc.display()))?;
    let host = line("host:")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{} -vV gives no host line", rustc.display()))?;
    Ok(Toolchain {
        listed: String::new(),
        cargo: cargo.to_path_buf(),
        rustc,
        root: toolchain_root(cargo),
        release,
        commit: line("commit-hash:").unwrap_or_default(),
        host,
        verbose,
    })
}

fn run(program: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{} does not run: {}", program.display(), e.kind()))?;
    if !out.status.success() {
        return Err(format!(
            "{} {} failed: {}",
            program.display(),
            args.join(" "),
            out.status
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The C linker a Rust build links with.
pub fn find_linker() -> Option<PathBuf> {
    ["/usr/bin/cc", "/usr/bin/gcc", "/usr/bin/clang"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub const RUSTC_VV: &str = "rustc 1.97.0 (abc123def 2026-10-01)\nbinary: rustc\ncommit-hash: abc123def4567890abc123def4567890abc123de\ncommit-date: 2026-10-01\nhost: x86_64-unknown-linux-gnu\nrelease: 1.97.0\nLLVM version: 21.1.0\n";

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A toolchain of shell scripts at `dir/bin`.
    pub fn fake_toolchain(dir: &Path, release: &str) {
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        script(
            &dir.join("bin/cargo"),
            &format!("echo 'cargo {release} (abc 2026-10-01)'"),
        );
        let verbose = RUSTC_VV.replace("1.97.0", release);
        script(
            &dir.join("bin/rustc"),
            &format!("cat <<'EOF'\n{verbose}EOF"),
        );
    }

    #[test]
    fn a_toolchain_is_probed_by_its_own_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tc");
        fake_toolchain(&dir, "1.97.0");
        let t = probe(&dir.join("bin/cargo")).unwrap();
        assert_eq!(
            (t.release.as_str(), t.host.as_str()),
            ("1.97.0", "x86_64-unknown-linux-gnu")
        );
        assert_eq!(t.commit, "abc123def4567890abc123def4567890abc123de");
        assert_eq!(t.rustc, dir.join("bin/rustc"));
        assert_eq!(t.root, dir);
        assert!(t.verbose.contains("LLVM version"));
        assert!(!is_rustup_proxy(&dir.join("bin/cargo")));
        assert!(probe(&dir.join("bin/missing")).is_err());
    }

    #[test]
    fn the_root_is_the_directory_above_bin() {
        assert_eq!(
            toolchain_root(Path::new("/usr/lib/rust-toolchains/1.97.0/bin/cargo")),
            Path::new("/usr/lib/rust-toolchains/1.97.0")
        );
        assert_eq!(
            toolchain_root(Path::new("/usr/bin/cargo")),
            Path::new("/usr")
        );
        assert_eq!(
            toolchain_root(Path::new("/opt/x/cargo")),
            Path::new("/opt/x")
        );
    }

    #[test]
    fn a_rustup_proxy_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        // Hard links of one program.
        let links = tmp.path().join("links");
        std::fs::create_dir_all(&links).unwrap();
        script(&links.join("rustup"), "echo proxy");
        std::fs::hard_link(links.join("rustup"), links.join("cargo")).unwrap();
        std::fs::hard_link(links.join("rustup"), links.join("rustc")).unwrap();
        assert!(is_rustup_proxy(&links.join("cargo")));
        let err = probe(&links.join("cargo")).unwrap_err();
        assert!(err.contains("rustup proxy"), "{err}");
        // Copies: equal contents.
        let copies = tmp.path().join("copies");
        std::fs::create_dir_all(&copies).unwrap();
        script(&copies.join("cargo"), "echo proxy");
        script(&copies.join("rustc"), "echo proxy");
        assert!(is_rustup_proxy(&copies.join("cargo")));
        // A symbolic link to a program named rustup.
        let sym = tmp.path().join("sym");
        std::fs::create_dir_all(&sym).unwrap();
        script(&sym.join("rustup"), "echo proxy");
        std::os::unix::fs::symlink("rustup", sym.join("cargo")).unwrap();
        script(&sym.join("rustc"), "echo other");
        assert!(is_rustup_proxy(&sym.join("cargo")));
        // A real layout.
        let real = tmp.path().join("real");
        fake_toolchain(&real, "1.97.0");
        assert!(!is_rustup_proxy(&real.join("bin/cargo")));
    }
}
