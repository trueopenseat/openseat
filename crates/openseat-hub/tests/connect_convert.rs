#![cfg(feature = "connect")]
//! A Python bundle of Posit Connect's clients through the Hub's
//! foreign-bundle API, with `[extensions.connect] enabled = true` (stage
//! 3b, piece C): it converts to a `fastapi` bundle whose `pylock.toml` is
//! chosen in the `convert` phase. The archive is the recorded one of
//! `rsconnect-python`. The Hub runs in this process with the `process`
//! backend.
//!
//! The first test runs a stand-in for uv. The second runs the real uv
//! against the package index, as the `e2e_*` tests do: it needs uv on the
//! `PATH`, Python at `/usr/local/bin/python3`, and a network that reaches
//! `pypi.org` and `files.pythonhosted.org`. Where one of them is missing
//! it says which and passes without running (it is no host test).
//!
//! The recorded bundle's `requirements.txt` lists `fastapi` alone:
//! Connect supplies the server. The conversion adds `uvicorn`, which the
//! `fastapi` type needs, to the packages it chooses versions for.

mod common;

use common::{PYTHON, find_uv, http, python_version};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSWORD: &str = "a password of the test";
const FIXTURE: &str = "../openseat-ext-connect/tests/fixtures/py-fastapi/archive";
const PYLOCK: &str = include_str!("../../openseat-exec/tests/fixtures/pylock/pylock.toml");

struct World {
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    _stop: tokio::sync::watch::Sender<bool>,
    token: String,
}

/// A stand-in for uv: `pip compile` writes the recorded `pylock.toml`;
/// anything else fails, so that nothing is installed.
fn fake_uv(dir: &Path) -> PathBuf {
    let lock = dir.join("recorded.pylock.toml");
    std::fs::write(&lock, PYLOCK).unwrap();
    let script = dir.join("uv");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --version ]; then echo 'uv 0.0.0-test'; exit 0; fi\n\
             [ \"$1 $2\" = \"pip compile\" ] || {{ echo \"not in this test: $1 $2\" >&2; exit 3; }}\n\
             grep -qx fastapi requirements.txt || exit 4\n\
             grep -qx uvicorn requirements.txt || exit 5\n\
             for a in \"$@\"; do if [ \"$prev\" = -o ]; then cp {} \"$a\"; fi; prev=$a; done\n",
            lock.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

async fn token_for(app: &App, user: &str, otp: &str) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: user.to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin: true,
        provider: None,
    };
    let refused = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(refused.detail.unwrap()).unwrap();
    app.auth
        .change_password_with_token(&change.change_token, PASSWORD, Some(client))
        .await
        .unwrap();
    request.password = PASSWORD.to_owned();
    app.auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token
}

impl World {
    fn start(uv: Option<PathBuf>) -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osc")
            .tempdir_in("/tmp")
            .unwrap();
        let uv = uv.unwrap_or_else(|| fake_uv(dir.path()));
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [tools]\nuv = \"{1}\"\n\
             [[interpreters.python]]\nversion = \"{2}\"\npath = \"{PYTHON}\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\
             [extensions.connect]\nenabled = true\n",
            dir.path().display(),
            uv.display(),
            python_version(),
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let (app, token) = runtime.block_on(async {
            let app = startup::build(config, None).await.unwrap();
            startup::recover(&app).await.unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            let token = token_for(&app, "admin", &otp).await;
            (app, token)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        World {
            runtime,
            _dir: dir,
            port,
            app,
            _stop: stop,
            token,
        }
    }

    fn api(&self, method: &str, path: &str, body: Option<&[u8]>, kind: &str) -> common::Reply {
        let bearer = format!("Bearer {}", self.token);
        http(
            self.port,
            method,
            "localhost",
            path,
            &[("Authorization", bearer.as_str()), ("Content-Type", kind)],
            body,
        )
    }

    /// Uploads the recorded bundle to a new space without a type, deploys
    /// it, and returns the ended deployment and its log. `requirements`
    /// replaces the bundle's `requirements.txt`.
    fn publish(&self, name: &str, requirements: Option<&str>) -> (serde_json::Value, String) {
        let body = serde_json::json!({ "name": name }).to_string();
        let created = self.api(
            "POST",
            "/api/v1/spaces",
            Some(body.as_bytes()),
            "application/json",
        );
        assert_eq!(created.status, 201, "{}", created.text());
        let reply = self.api(
            "POST",
            &format!("/api/v1/spaces/{name}/foreign-bundles?format=connect"),
            Some(&connect_archive(requirements)),
            "application/gzip",
        );
        assert_eq!(reply.status, 201, "{}", reply.text());
        let held = reply.json()["id"].as_str().unwrap().to_owned();
        let body = serde_json::json!({ "foreign_bundle_id": held }).to_string();
        let reply = self.api(
            "POST",
            &format!("/api/v1/spaces/{name}/deployments"),
            Some(body.as_bytes()),
            "application/json",
        );
        assert_eq!(reply.status, 202, "{}", reply.text());
        let id = reply.json()["id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(600);
        let ended = loop {
            let shown = self
                .api(
                    "GET",
                    &format!("/api/v1/deployments/{id}"),
                    None,
                    "application/json",
                )
                .json();
            if matches!(
                shown["state"].as_str().unwrap_or_default(),
                "succeeded" | "failed" | "cancelled"
            ) {
                break shown;
            }
            assert!(
                Instant::now() < deadline,
                "the deployment did not end: {shown}"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        let log = self
            .api(
                "GET",
                &format!("/api/v1/deployments/{id}/log"),
                None,
                "application/json",
            )
            .text();
        (ended, log)
    }

    /// The `pylock.toml` of the bundle the deployment made.
    fn pylock(&self, name: &str, ended: &serde_json::Value) -> String {
        let bundle: openseat_types::id::BundleId = ended["bundle_id"]
            .as_str()
            .expect("a converted bundle")
            .parse()
            .unwrap();
        let space = self.runtime.block_on(async {
            use openseat_store::repo::SpaceRepo;
            self.app.store.space_by_name(name).await.unwrap().unwrap()
        });
        std::fs::read_to_string(self.app.layout.bundle(space.id, bundle).join("pylock.toml"))
            .unwrap()
    }
}

/// The recorded archive of `rsconnect-python` for a FastAPI application:
/// `./` before each name, as the client writes it; with `requirements` in
/// place of its `requirements.txt`, which names `fastapi` alone.
fn connect_archive(requirements: Option<&str>) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for name in ["manifest.json", "requirements.txt", "app.py"] {
        let bytes = match (name, requirements) {
            ("requirements.txt", Some(text)) => text.as_bytes().to_vec(),
            _ => std::fs::read(dir.join(name)).unwrap(),
        };
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("./{name}"), bytes.as_slice())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[test]
fn a_python_connect_bundle_converts_with_a_lockfile_chosen_in_the_convert_phase() {
    let w = World::start(None);
    let (ended, log) = w.publish("fastapi-app", None);
    // The stand-in uv installs nothing: the deployment goes past its
    // conversion and fails later.
    assert_ne!(ended["error"]["phase"], "convert", "{ended}\n{log}");
    assert!(
        log.contains("Connect bundle of mode `python-fastapi`"),
        "{log}"
    );
    assert!(
        log.contains("package versions for requirements.txt are chosen today"),
        "{log}"
    );
    assert!(log.contains("  idna 3.10"), "{log}");
    assert!(
        log.contains("requirements.txt does not list uvicorn, which Connect supplies itself"),
        "{log}"
    );
    assert!(
        log.contains("uvicorn added, unpinned, to the packages of requirements.txt"),
        "{log}"
    );
    let pylock = w.pylock("fastapi-app", &ended);
    assert!(pylock.starts_with("# openseat: resolved from requirements sha256:"));
    assert!(pylock.ends_with(PYLOCK), "{pylock}");
    // The plan read the generated project file: a `fastapi` bundle.
    assert!(log.contains("\"name\":\"plan\""), "{log}");
}

/// Why the test against the package index cannot run here, if it
/// cannot: uv, the Python or the network is missing.
fn real_uv_missing() -> Option<String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let path = std::env::var_os("PATH").unwrap_or_default();
    let Some(uv) = std::env::split_paths(&path)
        .map(|dir| dir.join("uv"))
        .find(|candidate| candidate.is_file())
    else {
        return Some("uv is not on the PATH".to_owned());
    };
    if !Path::new(PYTHON).is_file() {
        return Some(format!("there is no Python at {PYTHON}"));
    }
    // The network: uv chooses a version of one small package.
    let probe = Command::new(&uv)
        .args(["pip", "compile", "-", "--no-header", "--python", PYTHON])
        .env("UV_NO_CONFIG", "1")
        .env("UV_PYTHON_DOWNLOADS", "never")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let mut probe = match probe {
        Ok(probe) => probe,
        Err(e) => return Some(format!("uv does not run: {e}")),
    };
    if let Some(mut stdin) = probe.stdin.take() {
        let _ = stdin.write_all(b"idna\n");
    }
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        match probe.try_wait() {
            Ok(Some(status)) if status.success() => return None,
            Ok(Some(_)) => {
                let mut message = String::new();
                if let Some(mut stderr) = probe.stderr.take() {
                    use std::io::Read;
                    let _ = stderr.read_to_string(&mut message);
                }
                return Some(format!(
                    "the package index cannot be reached: {}",
                    message.trim()
                ));
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
            }
            _ => {
                let _ = probe.kill();
                let _ = probe.wait();
                return Some("the package index did not answer within 90 seconds".to_owned());
            }
        }
    }
}

/// The recorded bundle's packages, pinned, still without `uvicorn`: the
/// versions of the Hub's own fixture, and `opentelemetry-api` below
/// 1.46.0. That release moved its log API to `opentelemetry.logs` and
/// takes `get_logger`'s arguments after the name by keyword only, while
/// FastAPI 0.165.x passes them by position (and no longer recognises the
/// moved, unconfigured provider): every request then fails with
/// `TypeError: get_logger() takes 1 positional argument`, and the
/// application never becomes ready. A bug between the two upstream
/// projects, not the Hub's.
const PINNED: &str = "fastapi==0.165.0\nopentelemetry-api==1.45.2\n";

/// Needs uv and the package index; see the top of the file. The bundle,
/// pinned ([`PINNED`]), is converted with `uvicorn` added, planned, built
/// and started.
#[test]
fn a_python_connect_bundle_is_resolved_by_uv_from_the_package_index() {
    if let Some(missing) = real_uv_missing() {
        eprintln!("SKIPPED: {missing}; this test needs uv, {PYTHON} and the package index");
        return;
    }
    let w = World::start(Some(find_uv()));
    let (ended, log) = w.publish("fastapi-real", Some(PINNED));
    let pylock = w.pylock("fastapi-real", &ended);
    assert!(pylock.contains("name = \"fastapi\""), "{pylock}");
    assert!(pylock.contains("name = \"uvicorn\""), "{pylock}");
    assert!(pylock.contains("sha256"), "{pylock}");
    assert!(log.contains("  fastapi 0.165.0"), "{log}");
    assert!(log.contains("  opentelemetry-api 1.45.2"), "{log}");
    assert!(log.contains("  uvicorn "), "{log}");
    assert!(
        log.contains("uvicorn added, unpinned, to the packages of requirements.txt"),
        "{log}"
    );
    // uv writes the lockfile to its output file only.
    assert!(!log.contains("lock-version"), "{log}");
    assert!(log.contains("package versions chosen today"), "{log}");
    assert_eq!(ended["state"], "succeeded", "{ended}\n{log}");
}

/// Needs uv and the package index. The recorded bundle as it is: what
/// today's releases of its packages do is reported and not judged, since
/// they are the index's. On 2026-12-04 they did not start, for the bug
/// named at [`PINNED`]. The conversion and the plan must pass.
#[test]
fn the_recorded_python_bundle_unpinned_is_reported() {
    if let Some(missing) = real_uv_missing() {
        eprintln!("SKIPPED: {missing}; this test needs uv, {PYTHON} and the package index");
        return;
    }
    let w = World::start(Some(find_uv()));
    let (ended, log) = w.publish("fastapi-unpinned", None);
    assert!(
        !matches!(ended["error"]["phase"].as_str(), Some("convert" | "plan")),
        "{ended}\n{log}"
    );
    if ended["state"] == "succeeded" {
        eprintln!("NOTE: today's releases of the recorded bundle's packages start");
    } else {
        eprintln!(
            "NOTE: today's releases of the recorded bundle's packages did not run ({} in {}): {}",
            ended["error"]["code"], ended["error"]["phase"], ended["error"]["message"]
        );
    }
}
