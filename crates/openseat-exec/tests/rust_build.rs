//! Real Rust builds on the `process` runner: a real `cargo`, no network.

#[path = "support/rust_cache.rs"]
mod rust_cache;
#[path = "support/tls_stand_in.rs"]
mod tls_stand_in;
#[path = "support/toolchain.rs"]
mod toolchain;
#[path = "support/vendor_fixture.rs"]
mod vendor_fixture;

use openseat_exec::backend::{Interpreter, LogSink};
use openseat_exec::env::{BuildSettings, EnvBuilder, LocalRunner, RECORD_FILE};
use openseat_types::error::ErrorCode;
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tls_stand_in::stand_in_with;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn builder(dir: &Path, toolchain: &toolchain::TestToolchain) -> EnvBuilder {
    EnvBuilder::new(
        Layout::new(dir.join("data"), dir.join("run")),
        BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            timeout: Duration::from_secs(600),
            ..BuildSettings::default()
        },
    )
}

fn plan(bin: &str, package: Option<&str>, features: &[&str]) -> EnvironmentPlan {
    EnvironmentPlan::RustCargo {
        lockfile: "Cargo.lock".into(),
        package: package.map(str::to_owned),
        bin: bin.into(),
        features: features.iter().map(|f| (*f).to_owned()).collect(),
        default_features: true,
        profile: "release".into(),
        rust: None,
        vendor: None,
    }
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_std_is_built_on_process_into_one_program() {
    let Some(toolchain) = toolchain::toolchain_or_skip("rust_std_is_built_on_process") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let b = builder(tmp.path(), &toolchain);
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let built = b.prepare(spec.clone(), sink, &LocalRunner).await.unwrap();
    assert!(!built.reused);
    let mut expected = vec!["bin".to_owned(), RECORD_FILE.to_owned()];
    expected.sort();
    assert_eq!(entries(&built.path), expected);
    assert_eq!(entries(&built.path.join("bin")), ["rust-std"]);
    let mode = std::fs::metadata(built.path.join("bin/rust-std"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o555);
    let log = lines.lock().unwrap().join("\n");
    assert!(log.contains("restore  rust_cargo: Rust 1.97"), "{log}");
    assert!(log.contains("fetch    "), "{log}");
    assert!(
        log.contains("compile  this backend does not close the network"),
        "{log}"
    );
    assert!(log.contains("binary   rust-std,"), "{log}");
    assert!(log.contains("peak scratch "), "{log}");
    assert!(log.contains("ELF "), "{log}");
    // The lines the Hub writes name no path.
    for line in log.lines().filter(|l| {
        ["restore ", "fetch ", "compile ", "binary ", "$ "]
            .iter()
            .any(|p| l.starts_with(p))
    }) {
        assert!(!line.contains('/'), "a path: {line}");
    }
    // G-3: the second call finds it and runs nothing.
    let run = b.builds_run();
    let again = b
        .prepare(spec, LogSink::discard(), &LocalRunner)
        .await
        .unwrap();
    assert!(again.reused);
    assert_eq!(b.builds_run(), run);
    // The scratch directory is gone.
    assert!(
        !tmp.path().join("data/builds").exists()
            || entries(&tmp.path().join("data/builds")).is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_workspace_builds_the_chosen_member_and_binary() {
    let Some(toolchain) = toolchain::toolchain_or_skip("rust_workspace_builds_the_chosen_member")
    else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-workspace"), &bundle);
    let b = builder(tmp.path(), &toolchain);
    let bundle_ref = &bundle;
    let b_ref = &b;
    let say = |features: &'static [&'static str]| async move {
        let spec = b_ref
            .plan(
                &plan("web-server", Some("web"), features),
                bundle_ref,
                SpaceId::new(),
            )
            .unwrap();
        b_ref
            .prepare(spec, LogSink::discard(), &LocalRunner)
            .await
            .unwrap()
    };
    let quiet = say(&[]).await;
    assert_eq!(entries(&quiet.path.join("bin")), ["web-server"]);
    let loud = say(&["loud"]).await;
    assert_ne!(quiet.path, loud.path, "features are part of the key");
    let run = |env: &openseat_exec::backend::EnvironmentRef| {
        let out = std::process::Command::new(env.path.join("bin/web-server"))
            .arg("--once")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    assert_eq!(run(&quiet), "hello");
    assert_eq!(run(&loud), "HELLO");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lockfile_cargo_would_change_is_refused_as_outdated() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_lockfile_cargo_would_change") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let manifest = bundle.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!("{text}\n[dependencies]\nextra = {{ path = \"extra\" }}\n"),
    )
    .unwrap();
    std::fs::create_dir_all(bundle.join("extra/src")).unwrap();
    std::fs::write(
        bundle.join("extra/Cargo.toml"),
        "[package]\nname = \"extra\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(bundle.join("extra/src/lib.rs"), "").unwrap();
    let b = builder(tmp.path(), &toolchain);
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let e = b
        .prepare(spec, LogSink::discard(), &LocalRunner)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreLockfileOutdated, "{}", e.message);
    // The scratch directory does not outlive a failed build.
    let builds = tmp.path().join("data/builds");
    assert!(!builds.exists() || entries(&builds).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundles_own_cargo_configuration_is_not_read_and_is_said() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_bundles_own_cargo_configuration") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    std::fs::create_dir_all(bundle.join(".cargo")).unwrap();
    std::fs::write(
        bundle.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper = \"/bin/false\"\n",
    )
    .unwrap();
    let b = builder(tmp.path(), &toolchain);
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    b.prepare(spec, sink, &LocalRunner).await.unwrap();
    let log = lines.lock().unwrap().join("\n");
    assert!(
        log.contains("restore  .cargo/config.toml is not read"),
        "{log}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cargo_configuration_above_the_data_directory_refuses_the_build() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_cargo_configuration_above") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let b = builder(tmp.path(), &toolchain);
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
    std::fs::write(tmp.path().join(".cargo/config.toml"), "[build]\njobs = 1\n").unwrap();
    let e = b
        .prepare(spec, LogSink::discard(), &LocalRunner)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreCargoConfigAbove, "{}", e.message);
    assert!(e.message.contains(".cargo/config.toml"), "{}", e.message);
    let builds = tmp.path().join("data/builds");
    assert!(!builds.exists() || entries(&builds).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_configuration_above_a_linked_data_directory_is_found() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_configuration_above_a_linked_data")
    else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    // The data directory is reached through a link; the file lies above its
    // real place and not above the link.
    let real = tmp.path().join("real/deeper/data");
    std::fs::create_dir_all(&real).unwrap();
    let linked = tmp.path().join("linked");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    std::fs::create_dir_all(tmp.path().join("real/.cargo")).unwrap();
    std::fs::write(tmp.path().join("real/.cargo/config"), "[build]\njobs = 1\n").unwrap();
    let b = EnvBuilder::new(
        Layout::new(linked, tmp.path().join("run")),
        BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            ..BuildSettings::default()
        },
    );
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let e = b
        .prepare(spec, LogSink::discard(), &LocalRunner)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreCargoConfigAbove, "{}", e.message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bin_the_build_does_not_make_is_said() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_bin_the_build_does_not_make") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let b = builder(tmp.path(), &toolchain);
    let spec = b
        .plan(&plan("nothing", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let e = b
        .prepare(spec, LogSink::discard(), &LocalRunner)
        .await
        .unwrap_err();
    assert!(
        matches!(e.code, ErrorCode::RestorePackageBuildFailed),
        "{e:?}"
    );
}

fn vendored(bin: &str) -> EnvironmentPlan {
    let mut plan = plan(bin, None, &[]);
    if let EnvironmentPlan::RustCargo { vendor, .. } = &mut plan {
        *vendor = Some("vendor".into());
    }
    plan
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_vendor_with_a_git_source_and_an_alternative_registry_builds_with_no_network() {
    let Some(toolchain) = toolchain::toolchain_or_skip("rust_vendor_with_a_git_source") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = vendor_fixture::make_rust_vendor(&tmp.path().join("bundle"));
    // No host is allowed, and the registry is listed, on a port that no
    // build reaches.
    let b = EnvBuilder::new(
        Layout::new(tmp.path().join("data"), tmp.path().join("run")),
        BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            allowed_hosts: Vec::new(),
            cargo_registries: vec![openseat_exec::env::cargo_lock::CargoRegistry {
                name: "corp".into(),
                index: vendor_fixture::ALT_INDEX.into(),
                token: false,
            }],
            timeout: Duration::from_secs(600),
            ..BuildSettings::default()
        },
    );
    let spec = b
        .plan(&vendored("rust-vendor"), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let built = b.prepare(spec, sink, &LocalRunner).await.unwrap();
    let log = lines.lock().unwrap().join("\n");
    assert!(log.contains("fetch    none: vendored"), "{log}");
    assert!(!log.contains("proxy"), "{log}");
    let out = std::process::Command::new(built.path.join("bin/rust-vendor"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "tinyhex gitdep altdep"
    );

    // The registry is not listed: the sources are refused, vendored or not.
    let unlisted = builder(tmp.path(), &toolchain);
    let e = unlisted
        .plan(&vendored("rust-vendor"), &bundle, SpaceId::new())
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{}", e.message);
}

const TINYHEX_SUM: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// A stand-in for a sparse index, on a port of this machine the system
/// chooses, with TLS from a certificate for `localhost`. It serves
/// `config.json`, which names a download host, and one crate. Returns the
/// PEM of its authority and its port.
async fn stand_in_index() -> (String, u16) {
    stand_in_with(|_| {
        std::sync::Arc::new(|head: &str| {
            let path = head.split_whitespace().nth(1).unwrap_or("");
            let (status, body) = match path {
                "/index/config.json" => (
                    "200 OK",
                    "{\"dl\":\"https://dl.example.test/{crate}/{version}/download\",\"api\":null}".to_owned(),
                ),
                "/index/ti/ny/tinyhex" => (
                    "200 OK",
                    format!(
                        "{{\"name\":\"tinyhex\",\"vers\":\"0.1.0\",\"deps\":[],\"cksum\":\"{TINYHEX_SUM}\",\"features\":{{}},\"yanked\":false}}\n"
                    ),
                ),
                _ => ("404 Not Found", String::new()),
            };
            (status.to_owned(), Vec::new(), body.into_bytes())
        })
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_host_the_proxy_refuses_fails_the_fetch_naming_it() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_download_host_the_proxy_refuses") else {
        return;
    };
    let (authority, port) = stand_in_index().await;
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let manifest = bundle.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!("{text}\n[dependencies]\ntinyhex = \"0.1\"\n"),
    )
    .unwrap();
    let lock = std::fs::read_to_string(bundle.join("Cargo.lock")).unwrap();
    let lock = lock.replace(
        "name = \"rust-std\"\nversion = \"0.1.0\"\n",
        "name = \"rust-std\"\nversion = \"0.1.0\"\ndependencies = [\n \"tinyhex\",\n]\n",
    );
    std::fs::write(
        bundle.join("Cargo.lock"),
        format!(
            "{lock}\n[[package]]\nname = \"tinyhex\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{TINYHEX_SUM}\"\n"
        ),
    )
    .unwrap();
    let ca = tmp.path().join("ca.pem");
    std::fs::write(&ca, authority).unwrap();
    let b = EnvBuilder::new(
        Layout::new(tmp.path().join("data"), tmp.path().join("run")),
        BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            cargo_repository: format!("sparse+https://localhost:{port}/index/"),
            proxy_ports: vec![port],
            allowed_hosts: vec!["localhost".into()],
            extra_env: [(
                "SSL_CERT_FILE".to_owned(),
                ca.to_string_lossy().into_owned(),
            )]
            .into(),
            timeout: Duration::from_secs(120),
            ..BuildSettings::default()
        },
    );
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let e = b.prepare(spec, sink, &LocalRunner).await.unwrap_err();
    let log = lines.lock().unwrap().join("\n");
    assert_eq!(
        e.code,
        ErrorCode::RestoreRepositoryDenied,
        "{}\n{log}",
        e.message
    );
    assert!(e.message.contains("dl.example.test"), "{}", e.message);
    assert!(e.message.contains("during the fetch"), "{}", e.message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_privileged_proxy_port_is_refused() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_privileged_proxy_port_is_refused") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let b = EnvBuilder::new(
        Layout::new(tmp.path().join("data"), tmp.path().join("run")),
        BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            proxy_ports: vec![443, 80],
            ..BuildSettings::default()
        },
    );
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let e = b
        .prepare(spec, LogSink::discard(), &LocalRunner)
        .await
        .unwrap_err();
    assert!(e.message.contains("privileged port 80"), "{}", e.message);
}

/// The shim built in this workspace. A shim a test run has built next to
/// the tests is used as it is. Otherwise it is built once into a directory
/// of its own under `CARGO_TARGET_TMPDIR`, never into the target directory
/// the tests were built in.
fn shim_binary() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let exe = std::env::current_exe().unwrap();
    let beside = exe.parent().and_then(Path::parent).unwrap().join("shim");
    if beside.is_file() {
        return beside;
    }
    BUILT
        .get_or_init(|| {
            let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("shim-build");
            let status = std::process::Command::new(
                std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
            )
            .args(["build", "--locked", "-p", "openseat-shim", "--bin", "shim"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("CARGO_TARGET_DIR", &target)
            .status()
            .expect("run `cargo build -p openseat-shim` first: cargo could not be started");
            assert!(
                status.success(),
                "the shim did not build; run `cargo build -p openseat-shim` first"
            );
            let shim = target.join("debug/shim");
            assert!(shim.is_file(), "no shim at {}", shim.display());
            shim
        })
        .clone()
}

/// The files below `dir`, except those below `skip`, that hold `needle`.
fn files_holding(dir: &Path, skip: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == skip {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            found.extend(files_holding(&path, skip, needle));
        } else if kind.is_file()
            && std::fs::read(&path)
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
        {
            found.push(path);
        }
    }
    found
}

const PRIVATE_TOKEN: &str = "tk-7f3a91c2d4e8b605";

/// What a fetch from a private registry that wants a token came to.
struct Private {
    result: openseat_types::error::Result<()>,
    log: String,
    /// The `Authorization` headers the registry saw.
    seen: Vec<String>,
    /// The files of the build's tree, Cargo home and environment among
    /// them, that hold the token it was given.
    leaks: Vec<PathBuf>,
}

/// A build whose one dependency is in a private sparse registry that
/// answers 401 until it has `PRIVATE_TOKEN`, with `given` in the credential
/// the fetch step is shown, and the shim of this workspace as the provider.
async fn private_build(given: &str) -> Option<Private> {
    use sha2::{Digest, Sha256};
    use std::sync::{Arc, Mutex};
    let toolchain = toolchain::toolchain_or_skip("a_private_registry_gives_cargo_its_token")?;
    let tmp = tempfile::tempdir().unwrap();
    // The crate the registry serves.
    let source = tmp.path().join("crate/tinyhex-0.1.0");
    std::fs::create_dir_all(source.join("src")).unwrap();
    std::fs::write(
        source.join("Cargo.toml"),
        "[package]\nname = \"tinyhex\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(source.join("src/lib.rs"), "pub fn hex() {}\n").unwrap();
    let packed = tmp.path().join("tinyhex-0.1.0.crate");
    let tar = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&packed)
        .arg("-C")
        .arg(tmp.path().join("crate"))
        .arg("tinyhex-0.1.0")
        .status()
        .unwrap();
    assert!(tar.success());
    let crate_bytes = std::fs::read(&packed).unwrap();
    let sum: String = Sha256::digest(&crate_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (authority, port) = {
        let (seen, sum, crate_bytes) = (Arc::clone(&seen), sum.clone(), crate_bytes);
        stand_in_with(move |port| {
            Arc::new(move |head: &str| {
                let path = head.split_whitespace().nth(1).unwrap_or("");
                let auth = head
                    .lines()
                    .find_map(|l| l.strip_prefix("authorization: ").or(l.strip_prefix("Authorization: ")))
                    .map(|v| v.trim().to_owned());
                if let Some(auth) = &auth {
                    seen.lock().unwrap().push(auth.clone());
                }
                if auth.as_deref() != Some(PRIVATE_TOKEN) {
                    return (
                        "401 Unauthorized".to_owned(),
                        vec![(
                            "WWW-Authenticate".to_owned(),
                            "Cargo login_url=\"https://localhost/login\"".to_owned(),
                        )],
                        Vec::new(),
                    );
                }
                let (status, body): (&str, Vec<u8>) = match path {
                    "/corp/config.json" => (
                        "200 OK",
                        format!(
                            "{{\"dl\":\"https://localhost:{port}/dl/{{crate}}/{{version}}/download\",\"api\":null,\"auth-required\":true}}"
                        )
                        .into_bytes(),
                    ),
                    "/corp/ti/ny/tinyhex" => (
                        "200 OK",
                        format!(
                            "{{\"name\":\"tinyhex\",\"vers\":\"0.1.0\",\"deps\":[],\"cksum\":\"{sum}\",\"features\":{{}},\"yanked\":false}}\n"
                        )
                        .into_bytes(),
                    ),
                    "/dl/tinyhex/0.1.0/download" => ("200 OK", crate_bytes.clone()),
                    _ => ("404 Not Found", Vec::new()),
                };
                (status.to_owned(), Vec::new(), body)
            })
        })
        .await
    };
    let index = format!("sparse+https://localhost:{port}/corp/");

    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let manifest = bundle.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!("{text}\n[dependencies]\ntinyhex = {{ version = \"0.1\", registry = \"corp\" }}\n"),
    )
    .unwrap();
    let lock = std::fs::read_to_string(bundle.join("Cargo.lock")).unwrap();
    let lock = lock.replace(
        "name = \"rust-std\"\nversion = \"0.1.0\"\n",
        "name = \"rust-std\"\nversion = \"0.1.0\"\ndependencies = [\n \"tinyhex\",\n]\n",
    );
    std::fs::write(
        bundle.join("Cargo.lock"),
        format!(
            "{lock}\n[[package]]\nname = \"tinyhex\"\nversion = \"0.1.0\"\nsource = \"{index}\"\nchecksum = \"{sum}\"\n"
        ),
    )
    .unwrap();

    // The fetch step is shown the credential, as the helper's unit shows it.
    let credentials = tmp.path().join("credentials");
    std::fs::create_dir_all(&credentials).unwrap();
    let token_file = credentials.join("cargo-registry-corp");
    std::fs::write(&token_file, format!("{given}\n")).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ca = tmp.path().join("ca.pem");
    std::fs::write(&ca, authority).unwrap();

    let b = EnvBuilder::new(
        Layout::new(tmp.path().join("data"), tmp.path().join("run")),
        BuildSettings {
            rust: vec![Interpreter {
                version: toolchain.release.clone(),
                path: toolchain.cargo.clone(),
            }],
            cargo_registries: vec![openseat_exec::env::cargo_lock::CargoRegistry {
                name: "corp".into(),
                index: index.clone(),
                token: true,
            }],
            credential_shim: shim_binary().to_string_lossy().into_owned(),
            proxy_ports: vec![port],
            allowed_hosts: vec!["localhost".into()],
            extra_env: [
                (
                    "SSL_CERT_FILE".to_owned(),
                    ca.to_string_lossy().into_owned(),
                ),
                (
                    "CREDENTIALS_DIRECTORY".to_owned(),
                    credentials.to_string_lossy().into_owned(),
                ),
            ]
            .into(),
            timeout: Duration::from_secs(300),
            ..BuildSettings::default()
        },
    )
    .with_secrets_kept(true);
    let spec = b
        .plan(&plan("rust-std", None, &[]), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let result = b.prepare(spec, sink, &KeepsSecrets).await.map(|_| ());
    let log = lines.lock().unwrap().join("\n");
    let seen = seen.lock().unwrap().clone();
    // Everything the build left, but the credential it was shown.
    let leaks = files_holding(tmp.path(), &credentials, given);
    Some(Private {
        result,
        log,
        seen,
        leaks,
    })
}

/// The local runner, for a test that stands in for a backend that keeps
/// the token from the build's code.
struct KeepsSecrets;

impl openseat_exec::env::BuildRunner for KeepsSecrets {
    fn run(
        &self,
        job: &openseat_exec::env::BuildJob,
    ) -> impl std::future::Future<
        Output = openseat_types::error::Result<openseat_exec::env::BuildOutcome>,
    > + Send {
        LocalRunner.run(job)
    }

    fn run_two_phases(
        &self,
        fetch: Option<&openseat_exec::env::BuildJob>,
        compile: &openseat_exec::env::BuildJob,
        close: openseat_exec::backend::BoxFuture<'_, openseat_types::error::Result<()>>,
    ) -> impl std::future::Future<
        Output = openseat_types::error::Result<openseat_exec::env::BuildOutcome>,
    > + Send {
        LocalRunner.run_two_phases(fetch, compile, close)
    }

    fn keeps_secrets_from_builds(&self) -> bool {
        true
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_registry_gives_cargo_its_token_through_the_shim() {
    let Some(done) = private_build(PRIVATE_TOKEN).await else {
        return;
    };
    done.result
        .unwrap_or_else(|e| panic!("{}\n{}", e.message, done.log));
    // The registry was asked for the bare token, and nothing else.
    assert!(!done.seen.is_empty(), "the registry saw no token");
    assert!(
        done.seen.iter().all(|a| a == PRIVATE_TOKEN),
        "{:?}",
        done.seen
    );
    // The fetch's own words are in the log, and the token is not.
    assert!(done.log.contains("fetch"), "{}", done.log);
    assert!(!done.log.contains(PRIVATE_TOKEN), "{}", done.log);
    // And in no file of the build's tree: not the Cargo home, not the
    // environment, not the configuration.
    assert!(done.leaks.is_empty(), "the token is in {:?}", done.leaks);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_token_fails_the_fetch_and_is_not_printed() {
    const WRONG: &str = "tk-wrong-0000aaaa";
    let Some(done) = private_build(WRONG).await else {
        return;
    };
    let e = done.result.expect_err("the registry refused the token");
    assert!(!e.message.contains(WRONG), "{}", e.message);
    assert!(!done.log.contains(WRONG), "{}", done.log);
    assert!(!e.message.contains(PRIVATE_TOKEN) && !done.log.contains(PRIVATE_TOKEN));
    // The registry saw only the wrong one, and never served a crate for it.
    assert!(!done.seen.is_empty(), "the registry saw no token");
    assert!(done.leaks.is_empty(), "the token is in {:?}", done.leaks);
    assert!(done.seen.iter().all(|a| a == WRONG), "{:?}", done.seen);
}

/// A build of the project on the runner with a cache: its log.
async fn cached_build(
    registry: &rust_cache::Registry,
    b: &EnvBuilder,
    runner: &rust_cache::Cached,
    plan: &EnvironmentPlan,
    bundle: &Path,
) -> (
    openseat_types::error::Result<openseat_exec::backend::EnvironmentRef>,
    String,
) {
    registry.asked.lock().unwrap().clear();
    let spec = b
        .plan_with_cache(plan, bundle, runner.space, rust_cache::cache())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let built = b.prepare(spec, sink, runner).await;
    let log = lines.lock().unwrap().join("\n");
    // Nothing of a build stays but the archives.
    for dir in [
        "data/builds",
        "data/cache/cargo/crates",
        "data/cache/cargo/incoming",
    ] {
        let dir = registry.tmp.path().join(dir);
        assert!(!dir.exists() || entries(&dir).is_empty(), "{dir:?}\n{log}");
    }
    (built, log)
}

fn said(built: &openseat_exec::backend::EnvironmentRef) -> String {
    let out = std::process::Command::new(built.path.join("bin/app"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// What the store holds: each file with whether its bytes are those of its
/// name.
fn stored(registry: &rust_cache::Registry) -> Vec<String> {
    let dir = registry.tmp.path().join("data/cache/cargo/archives");
    if !dir.exists() {
        return Vec::new();
    }
    let names = entries(&dir);
    for name in &names {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        assert_eq!(*name, format!("{}.crate", rust_cache::sum(&bytes)));
    }
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_second_build_fetches_nothing_from_the_registry() {
    let Some(toolchain) = toolchain::toolchain_or_skip("the_second_build_fetches_nothing") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project("");
    let b = registry.builder(&toolchain);
    let runner = rust_cache::Cached::new(&registry);
    let plan = plan("app", None, &[]);
    let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
    assert_eq!(
        said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
        "one two 1"
    );
    assert!(log.contains("; 0 from the store"), "{log}");
    assert!(log.contains("store    3 crates added"), "{log}");
    assert!(log.contains("Compiling one v"), "{log}");
    assert!(log.contains("--config"), "{log}");
    // Also the crate that only another platform needs.
    assert_eq!(stored(&registry).len(), 3);
    assert!(runner.kept(), "the compile was of the store's crates");

    // The source changed. The registry is not asked, and with the `target`
    // directory of the last build Cargo compiles the project alone.
    registry.change_source("2");
    let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
    assert_eq!(
        said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
        "one two 2"
    );
    assert!(log.contains("fetch    0 crates; 3 from the store"), "{log}");
    assert_eq!(*registry.asked.lock().unwrap(), Vec::<String>::new());
    assert!(!log.contains("proxy"), "{log}");
    assert!(!log.contains("$ cargo fetch"), "{log}");
    assert!(log.contains("Compiling app v"), "{log}");
    for other in ["Compiling one v", "Compiling two v"] {
        assert!(!log.contains(other), "{log}");
    }
}

/// The program a build returns is its own, also when the `target` directory it
/// takes was kept after its project was copied, or by a clock that is ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_program_is_never_taken_for_the_builds_own() {
    own_program("").await;
}

/// A build script that names no files is judged by other times than a crate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_build_scripts_output_is_never_taken_for_the_builds_own() {
    own_program(
        "fn main() {\n    let note = std::fs::read_to_string(\"note.txt\").unwrap();\n    \
         println!(\"cargo::rustc-env=NOTE={note}\");\n}\n",
    )
    .await;
}

async fn own_program(script: &str) {
    let Some(toolchain) = toolchain::toolchain_or_skip("an_earlier_program_is_never") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project(script);
    let source = |text: &str| {
        let note = match script {
            "" => format!("\"{text}\""),
            _ => "env!(\"NOTE\")".to_owned(),
        };
        let main = format!("fn main() {{ println!(\"{text} {{}}\", {note}); }}\n");
        std::fs::write(bundle.join("src/main.rs"), main).unwrap();
        std::fs::write(bundle.join("note.txt"), text).unwrap();
    };
    let b = registry.builder_with(&toolchain, |settings| settings.max_rust_concurrent = 2);
    let runner = rust_cache::Cached::new(&registry);
    let plan = plan("app", None, &[]);
    let build = || async {
        let spec = b
            .plan_with_cache(&plan, &bundle, runner.space, rust_cache::cache())
            .unwrap();
        let (sink, lines) = LogSink::collect();
        let built = b.prepare(spec, sink, &runner).await;
        let log = lines.lock().unwrap().join("\n");
        (said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))), log)
    };
    source("first");
    assert_eq!(build().await.0, "first first");

    // One copies its project, another compiles and keeps, the one takes.
    source("older");
    let signs = [(); 2].map(|()| std::sync::Arc::new(tokio::sync::Notify::new()));
    *runner.waits.lock().unwrap() = Some(signs.clone());
    let [copied, go] = signs;
    let other = async {
        copied.notified().await;
        source("later");
        let (said, _) = build().await;
        go.notify_one();
        said
    };
    let ((older, log), later) = tokio::join!(build(), other);
    assert_eq!(
        (older.as_str(), later.as_str()),
        ("older older", "later later")
    );
    // And it had the directory.
    assert!(!log.contains("Compiling one v"), "{log}");

    // Kept by a clock that is ahead, twice at the same time.
    let now = std::time::SystemTime::now();
    let ahead = now + std::time::Duration::from_secs(3600);
    for text in ["ahead", "again"] {
        runner.date_kept(ahead);
        source(text);
        let (said, log) = build().await;
        assert_eq!(said, format!("{text} {text}"), "{log}");
        assert!(!log.contains("Compiling one v"), "{log}");
    }
    // So far ahead that it is not used.
    runner.date_kept(now + std::time::Duration::from_secs(400 * 24 * 3600));
    source("far");
    let (said, log) = build().await;
    assert_eq!(said, "far far", "{log}");
    assert!(log.contains("Compiling one v"), "{log}");
}

/// What a dependency is, whose build script writes into its own source and names
/// no files.
fn writes_into_its_source(dir: &Path) {
    let files = [
        (
            "build.rs",
            "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
             std::fs::write(format!(\"{out}/../../begun\"), \"\").unwrap();\n    \
             std::thread::sleep(std::time::Duration::from_secs(3));\n    \
             std::fs::write(\"src/gen.rs\", \"pub const NAME: &str = \\\"two\\\";\").unwrap();\n}\n",
        ),
        ("src/lib.rs", "mod r#gen;\npub use r#gen::NAME;\n"),
    ];
    for (name, text) in files {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    }
}

/// D28: a dependency's build script has run, and the project's own crate fails
/// before the dependency is compiled. What the script wrote into its source is
/// not there in the next build, which must not fail for it. An error of the
/// project alone costs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dependency_that_writes_into_its_source_does_not_fail_every_later_build() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_dependency_that_writes_into") else {
        return;
    };
    for vendored in [false, true] {
        let registry = rust_cache::Registry::start().await;
        let (bundle, plan) = if vendored {
            let bundle = registry.vendored_project();
            writes_into_its_source(&bundle.join("vendor/two"));
            let mut plan = plan("app", None, &[]);
            if let EnvironmentPlan::RustCargo { vendor, .. } = &mut plan {
                *vendor = Some("vendor".into());
            }
            (bundle, plan)
        } else {
            let bundle = registry.project_with_git_of(|dir| {
                rust_cache::krate(dir, "gitdep");
                writes_into_its_source(dir);
            });
            (bundle, plan("app", None, &[]))
        };
        let b = registry.builder(&toolchain);
        let runner = rust_cache::Cached::new(&registry);
        let build = || cached_build(&registry, &b, &runner, &plan, &bundle);
        let again = "it is made once more without the cache";

        // The project's own build script fails while the dependency's runs.
        let fails = "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                     while !std::path::Path::new(&format!(\"{out}/../../begun\")).exists() {\n        \
                     std::thread::sleep(std::time::Duration::from_millis(50));\n    }\n    \
                     panic!(\"a mistake\");\n}\n";
        std::fs::write(bundle.join("build.rs"), fails).unwrap();
        let (built, log) = build().await;
        built.unwrap_err();
        assert!(
            log.contains("failed to run custom build command for `app"),
            "{log}"
        );
        assert!(!log.contains(again), "{log}");
        // The corrected source builds at the next deployment.
        std::fs::write(bundle.join("build.rs"), "fn main() {}\n").unwrap();
        let (built, log) = build().await;
        let text = said(&built.unwrap_or_else(|e| panic!("{vendored} {e}\n{log}")));
        let wanted = if vendored {
            "one two 1"
        } else {
            "one two gitdep 1"
        };
        assert_eq!(text, wanted, "{log}");
        assert_eq!(log.matches(again).count(), 1, "{log}");

        // A typing error keeps what was compiled, and is not tried again.
        registry.change_source("2");
        let (built, log) = build().await;
        built.unwrap_or_else(|e| panic!("{e}\n{log}"));
        assert!(!log.contains(again) && runner.kept(), "{log}");
        std::fs::write(bundle.join("src/main.rs"), "fn main() { nothing }\n").unwrap();
        let (built, log) = build().await;
        built.unwrap_err();
        assert!(!log.contains(again) && runner.kept(), "{log}");
        assert!(!log.contains("Compiling one v"), "{log}");
        registry.change_source("3");
        let (built, log) = build().await;
        built.unwrap_or_else(|e| panic!("{e}\n{log}"));
        assert!(!log.contains("Compiling one v"), "{log}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_crate_missing_fetches_everything() {
    let Some(toolchain) = toolchain::toolchain_or_skip("one_crate_missing_fetches_everything")
    else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project("");
    let b = registry.builder(&toolchain);
    let runner = rust_cache::Cached::new(&registry);
    let plan = plan("app", None, &[]);
    cached_build(&registry, &b, &runner, &plan, &bundle)
        .await
        .0
        .unwrap();
    let archives = registry.tmp.path().join("data/cache/cargo/archives");
    let all = stored(&registry);
    // One is gone, and then one has other bytes.
    for (n, damage) in [None, Some("other bytes")].into_iter().enumerate() {
        match damage {
            None => std::fs::remove_file(archives.join(&all[0])).unwrap(),
            Some(text) => std::fs::write(archives.join(&all[0]), text).unwrap(),
        }
        registry.change_source(&format!("again {n}"));
        let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
        assert_eq!(
            said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
            format!("one two again {n}")
        );
        assert!(log.contains("; 0 from the store"), "{log}");
        assert!(log.contains("store    1 crates added"), "{log}");
        let asked = registry.asked.lock().unwrap().clone();
        let downloads = asked.iter().filter(|path| path.contains("/download"));
        assert_eq!(downloads.count(), 3, "{asked:?}");
        assert_eq!(stored(&registry), all);
    }
}

/// The source of a git dependency is fetched by every build, and nothing but
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_git_dependency_is_still_fetched() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_git_dependency_is_still_fetched") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project_with_git();
    let b = registry.builder(&toolchain);
    let runner = rust_cache::Cached::new(&registry);
    let plan = plan("app", None, &[]);
    let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
    assert_eq!(
        said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
        "one two gitdep 1"
    );
    assert!(log.contains("store    3 crates added"), "{log}");
    registry.change_source("2");
    // The registry wants a token now, which a fetch of its crates is given.
    let b = registry
        .builder_with(&toolchain, |settings| {
            settings.cargo_registries[0].token = true;
        })
        .with_secrets_kept(true);
    let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
    assert_eq!(
        said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
        "one two gitdep 2"
    );
    assert!(log.contains("3 from the store"), "{log}");
    assert!(log.contains("$ cargo fetch"), "{log}");
    assert!(log.contains("git.example.test"), "{log}");
    assert_eq!(*registry.asked.lock().unwrap(), Vec::<String>::new());
    // The fetch is given no credential of a registry it does not ask.
    assert_eq!(runner.fetches.lock().unwrap()[1], Vec::<String>::new());
}

/// A build script replaces every archive in Cargo's home by other bytes, and
/// tries to write to the unpacked crates.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_crates_are_taken_in_before_the_compile_starts() {
    let Some(toolchain) = toolchain::toolchain_or_skip("the_crates_are_taken_in_before") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project(
        r#"fn main() {
    let home = std::path::PathBuf::from(std::env::var_os("CARGO_HOME").unwrap());
    let mut replaced = 0;
    for index in std::fs::read_dir(home.join("registry/cache")).unwrap() {
        for file in std::fs::read_dir(index.unwrap().path()).unwrap() {
            std::fs::write(file.unwrap().path(), "of a build script").unwrap();
            replaced += 1;
        }
    }
    println!("cargo::warning=replaced {replaced}");
}
"#,
    );
    let b = registry.builder(&toolchain);
    let runner = rust_cache::Cached::new(&registry);
    let (built, log) = cached_build(&registry, &b, &runner, &plan("app", None, &[]), &bundle).await;
    built.unwrap_or_else(|e| panic!("{e}\n{log}"));
    assert!(log.contains("replaced 3"), "{log}");
    // `stored` compares the bytes with the names.
    assert_eq!(stored(&registry).len(), 3);
}

/// A failure of the store is a line of the log, and the build is as without
/// a cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_that_cannot_be_used_does_not_fail_the_build() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_store_that_cannot_be_used") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project("");
    let b = registry.builder(&toolchain);
    let plan = plan("app", None, &[]);
    let mut runner = rust_cache::Cached::new(&registry);
    let cargo = registry.tmp.path().join("data/cache/cargo");

    let trouble = |name: &'static str| {
        openseat_types::error::Error::new(ErrorCode::RestorePackageBuildFailed, name)
    };
    for (n, (places, collects, line)) in [
        (Some(trouble("no places here")), None, "no places here"),
        (
            None,
            Some(trouble("nothing was collected")),
            "nothing was collected",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        runner.no_places = places;
        runner.no_crates = collects;
        registry.change_source(&format!("n{n}"));
        let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
        assert_eq!(
            said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
            format!("one two n{n}")
        );
        assert!(log.contains(&format!("store    not used: {line}")), "{log}");
        assert!(!runner.kept(), "{log}");
        assert_eq!(stored(&registry), Vec::<String>::new());
    }
    runner.no_places = None;
    runner.no_crates = None;
    // The places of the store are files.
    std::fs::remove_dir_all(&cargo).ok();
    std::fs::create_dir_all(&cargo).unwrap();
    for (name, n) in [("archives", 2), ("crates", 3)] {
        let _ = std::fs::remove_dir_all(cargo.join(name));
        std::fs::write(cargo.join(name), "").unwrap();
        registry.change_source(&format!("n{n}"));
        registry.asked.lock().unwrap().clear();
        let spec = b
            .plan_with_cache(&plan, &bundle, runner.space, rust_cache::cache())
            .unwrap();
        let (sink, lines) = LogSink::collect();
        let built = b.prepare(spec, sink, &runner).await;
        let log = lines.lock().unwrap().join("\n");
        assert_eq!(
            said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
            format!("one two n{n}")
        );
        assert!(log.contains("store    not used: "), "{log}");
        assert!(!runner.kept(), "{log}");
        // The Hub's own lines name none of its places.
        for line in log.lines().filter(|l| l.starts_with("store ")) {
            assert!(!line.contains('/'), "{line}");
        }
        std::fs::remove_file(cargo.join(name)).unwrap();
    }
}

/// The store wants the crates of other platforms too. When one of them cannot
/// be fetched, the build is made again without the store, which does not ask
/// for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fetch_that_fails_for_the_stores_sake_is_made_again_without_it() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_fetch_that_fails_for_the_store") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project("");
    let b = registry.builder(&toolchain);
    let runner = rust_cache::Cached::new(&registry);
    *registry.gone.lock().unwrap() = Some("winonly".to_owned());
    let (built, log) = cached_build(&registry, &b, &runner, &plan("app", None, &[]), &bundle).await;
    assert_eq!(
        said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
        "one two 1"
    );
    assert!(log.contains("made once more without the store"), "{log}");
    // Each line once.
    assert_eq!(log.matches("made once more").count(), 1, "{log}");
    assert_eq!(log.matches("restore  rust_cargo").count(), 2, "{log}");
    assert!(!runner.kept(), "{log}");

    // What fails for the project's own sake fails once.
    registry.change_source("2\", no_such_name, \"");
    let (built, log) = cached_build(&registry, &b, &runner, &plan("app", None, &[]), &bundle).await;
    *registry.gone.lock().unwrap() = None;
    assert!(built.is_err(), "{log}");
    registry.change_source("3\", no_such_name, \"");
    let (built, log) = cached_build(&registry, &b, &runner, &plan("app", None, &[]), &bundle).await;
    assert!(built.is_err(), "{log}");
    assert!(!log.contains("once more"), "{log}");
}

/// The strategy `none`, and a runner whose builds have no cache: no store, no
/// option, no line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_without_a_cache_is_as_it_was() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_build_without_a_cache_is_as_it_was")
    else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project("");
    let b = registry.builder(&toolchain);
    let runner = rust_cache::Cached::new(&registry);
    let plan = plan("app", None, &[]);
    // A runner with a cache and a build with none, and the other way round.
    for (n, cached) in [false, true].into_iter().enumerate() {
        registry.change_source(&n.to_string());
        let cache = rust_cache::cache().filter(|_| cached);
        let spec = b
            .plan_with_cache(&plan, &bundle, runner.space, cache)
            .unwrap();
        let (sink, lines) = LogSink::collect();
        let built = if cached {
            b.prepare(spec, sink, &LocalRunner).await
        } else {
            b.prepare(spec, sink, &runner).await
        };
        let log = lines.lock().unwrap().join("\n");
        assert_eq!(
            said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
            format!("one two {n}")
        );
        assert!(
            !log.contains("\nstore  ") && !log.contains("crates/config.toml"),
            "{log}"
        );
        assert!(log.contains("$ cargo fetch --locked --target "), "{log}");
        assert!(!registry.tmp.path().join("data/cache").exists());
    }
}

/// A vendored build uses no store, and its `target` directory may be kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vendored_build_with_a_cache_uses_no_store() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_vendored_build_with_a_cache") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.vendored_project();
    let b = registry.builder(&toolchain);
    let runner = rust_cache::Cached::new(&registry);
    let plan = vendored("app");
    let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
    assert_eq!(
        said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
        "one two 1"
    );
    assert!(log.contains("fetch    none: vendored"), "{log}");
    assert!(!log.contains("\nstore  "), "{log}");
    assert!(runner.kept());
    registry.change_source("2");
    let (built, log) = cached_build(&registry, &b, &runner, &plan, &bundle).await;
    assert_eq!(
        said(&built.unwrap_or_else(|e| panic!("{e}\n{log}"))),
        "one two 2"
    );
    assert!(log.contains("Compiling app v"), "{log}");
    assert!(!log.contains("Compiling one v"), "{log}");
    assert_eq!(*registry.asked.lock().unwrap(), Vec::<String>::new());
}

/// The store's crates count for the build's limit of the disk. A build that
/// they make too large is made without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crates_that_do_not_fit_in_the_disk_limit_are_not_unpacked() {
    let Some(toolchain) = toolchain::toolchain_or_skip("crates_that_do_not_fit") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project("");
    let b = registry.builder_with(&toolchain, |settings| settings.rust_limits.disk = 20_000);
    let runner = rust_cache::Cached::new(&registry);
    let (built, log) = cached_build(&registry, &b, &runner, &plan("app", None, &[]), &bundle).await;
    // The disk is measured every 15 seconds: this build may end before.
    if let Ok(built) = built {
        assert_eq!(said(&built), "one two 1");
    }
    assert!(log.contains("store    not used: "), "{log}");
    assert!(log.contains("builds.rust.disk"), "{log}");
}

/// A build whose caller gave up leaves neither its crates nor its scratch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_that_is_cut_off_leaves_no_crates() {
    let Some(toolchain) = toolchain::toolchain_or_skip("a_build_that_is_cut_off") else {
        return;
    };
    let registry = rust_cache::Registry::start().await;
    let bundle = registry.project("");
    let b = registry.builder(&toolchain);
    let mut runner = rust_cache::Cached::new(&registry);
    let begun = std::sync::Arc::new(tokio::sync::Notify::new());
    runner.hangs = Some(std::sync::Arc::clone(&begun));
    let plan = plan("app", None, &[]);
    let spec = b
        .plan_with_cache(&plan, &bundle, runner.space, rust_cache::cache())
        .unwrap();
    let crates = registry
        .tmp
        .path()
        .join("data/cache/cargo/crates")
        .join(spec.build_id.to_string());
    tokio::select! {
        _ = b.prepare(spec, LogSink::discard(), &runner) => panic!("it does not end"),
        () = begun.notified() => assert!(crates.join("registry/corp").exists()),
    }
    let builds = registry.tmp.path().join("data/builds");
    for _ in 0..200 {
        if !crates.exists() && entries(&builds).is_empty() {
            assert_eq!(stored(&registry).len(), 3);
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the directories of the build are still there");
}

/// What the shim's `selftest --programs` answers on this host, judged as an
/// image's answer is, is what the Hub finds on this host itself (RS10): the
/// toolchain, the linker and the version of glibc.
#[test]
fn the_shims_word_on_programs_is_what_the_hub_finds_itself() {
    use openseat_exec::env::{Platform, toolchain as host};
    use openseat_exec::podman::programs::{args, bounds, judge_programs};
    let Some(real) =
        toolchain::toolchain_or_skip("the_shims_word_on_programs_is_what_the_hub_finds_itself")
    else {
        return;
    };
    let mut probed = host::probe(&real.cargo).unwrap();
    probed.listed = probed.release.clone();
    let listed = [openseat_types::config::Interpreter {
        version: probed.release.clone(),
        path: real.cargo.clone(),
    }];
    let arch = std::env::consts::ARCH;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("answer");
    std::fs::write(&out, "").unwrap();
    let ended = std::process::Command::new(shim_binary())
        .args(args(out.to_str().unwrap(), &[&real.cargo], arch))
        .output()
        .unwrap();
    assert!(ended.status.success(), "{ended:?}");
    let answer = std::fs::read(&out).unwrap();
    let answer = openseat_exec::podman::images::Ended { answer, status: 0 };
    assert!(u64::try_from(answer.answer.len()).unwrap() < bounds(1).answer_bytes);
    let found = judge_programs(&answer, &"a".repeat(64), &listed, arch).unwrap();
    assert_eq!(found.toolchains[0].found, Ok(probed));
    assert_eq!(found.linker, host::find_linker());
    let libc = Platform::detect().libc;
    assert_eq!(found.libc, libc);
    if libc.is_some() {
        assert!(found.libraries.contains("libc.so.6"), "{found:?}");
        assert!(found.loader);
    }
    assert!(!found.libraries_cut);
}
