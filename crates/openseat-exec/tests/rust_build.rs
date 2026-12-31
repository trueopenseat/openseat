//! Real Rust builds on the `process` runner: a real `cargo`, no network.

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

/// What a stand-in answers to a request: the status line's text, further
/// headers and the body. It is given the request's head.
type Answer =
    std::sync::Arc<dyn Fn(&str) -> (String, Vec<(String, String)>, Vec<u8>) + Send + Sync>;

/// The stand-in with answers of the caller's, who is told the port first.
async fn stand_in_with(make: impl FnOnce(u16) -> Answer) -> (String, u16) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, SanType};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("a loopback port can be bound");
    let port = listener.local_addr().unwrap().port();
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "stand-in authority");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "stand-in index");
    params
        .subject_alt_names
        .push(SanType::DnsName("localhost".try_into().unwrap()));
    let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let answer = make(port);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let answer = Arc::clone(&answer);
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let (status, headers, body) = answer(&text);
                let mut reply = format!("HTTP/1.1 {status}\r\n");
                for (name, value) in headers {
                    reply.push_str(&format!("{name}: {value}\r\n"));
                }
                reply.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                ));
                let mut reply = reply.into_bytes();
                reply.extend_from_slice(&body);
                let _ = tls.write_all(&reply).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (ca.pem(), port)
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
