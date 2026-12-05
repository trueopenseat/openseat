//! The backend conformance suite: what every backend must do, written
//! against the `Backend` interface alone.
//!
//! The cases start a tiny test server (Python, standard library only) that
//! serves HTTP on the instance's Unix socket. A case panics with a message
//! when the backend does not behave; call the cases from a test.

pub mod lifecycle;
pub mod protections;
pub mod runs;

use crate::backend::{Backend, Check, InstanceRef, ProbeResult};
use openseat_types::id::{BundleId, InstanceId, SpaceId, VersionId};
use openseat_types::paths::Layout;
use openseat_types::settings::Network;
use openseat_types::spec::{InstanceMetadata, InstanceSpec, Limits};
use openseat_types::units::ByteSize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The test server's source.
pub const TEST_SERVER: &str = include_str!("test_server.py");

/// A spec with new ids and plain limits, for tests that need one and do
/// not care what it runs.
pub fn test_spec(command: Vec<String>, env: BTreeMap<String, String>) -> InstanceSpec {
    let instance_id = InstanceId::new();
    let space_id = SpaceId::new();
    let version_id = VersionId::new();
    InstanceSpec {
        instance_id: instance_id.clone(),
        space_id,
        version_id,
        command,
        env,
        workdir: PathBuf::from("/"),
        bundle_path: PathBuf::from("/"),
        env_path: PathBuf::from("/"),
        interpreter_path: PathBuf::from("/"),
        space_data_path: PathBuf::from("/"),
        limits: Limits {
            cpu: 1.0,
            memory: ByteSize::from_gib(1),
            pids: 64,
        },
        network: Network::Allow,
        metadata: InstanceMetadata {
            instance_id,
            space_id,
            version_id,
            spec_hash: "conformance".to_owned(),
            started_at: 0,
            user_id: None,
        },
        image: None,
    }
}

/// How the suite makes instance specs for the test server.
#[derive(Clone, Debug)]
pub struct Harness {
    layout: Layout,
    python: PathBuf,
    bundle: PathBuf,
    space: SpaceId,
    env_path: PathBuf,
}

impl Harness {
    /// Writes the test server into a bundle directory under the layout.
    /// `python` is a Python 3 interpreter the backend may run.
    pub fn new(layout: &Layout, python: impl Into<PathBuf>) -> std::io::Result<Self> {
        let space = SpaceId::new();
        let bundle = layout.bundle(space, BundleId::new());
        std::fs::create_dir_all(&bundle)?;
        std::fs::write(bundle.join("test_server.py"), TEST_SERVER)?;
        Ok(Self {
            layout: layout.clone(),
            python: python.into(),
            bundle,
            space,
            env_path: PathBuf::from("/"),
        })
    }

    /// Names the environment directory of every spec. The test server
    /// needs no packages, so any finished environment will do; a backend
    /// that checks the path, as the systemd backend's helper does, needs
    /// a real one.
    #[must_use]
    pub fn with_env_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.env_path = path.into();
        self
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn bundle(&self) -> &Path {
        &self.bundle
    }

    /// A spec that runs the test server with these flags, in the harness's
    /// space.
    pub fn spec(&self, flags: &[&str]) -> InstanceSpec {
        self.spec_in(self.space, flags)
    }

    /// The same for another space.
    pub fn spec_in(&self, space: SpaceId, flags: &[&str]) -> InstanceSpec {
        let mut spec = test_spec(Vec::new(), BTreeMap::new());
        let socket = self.layout.instance_socket(&spec.instance_id);
        // A bundle belongs to one space; a backend may refuse to run one
        // space's bundle for another, as the systemd backend's helper
        // does. So another space gets its own copy.
        let bundle = if space == self.space {
            self.bundle.clone()
        } else {
            let bundle = self.layout.bundle(space, BundleId::new());
            std::fs::create_dir_all(&bundle).expect("the bundles directory is writable");
            std::fs::write(bundle.join("test_server.py"), TEST_SERVER)
                .expect("the bundle is writable");
            bundle
        };
        let mut command = vec![
            self.python.to_string_lossy().into_owned(),
            bundle.join("test_server.py").to_string_lossy().into_owned(),
            socket.to_string_lossy().into_owned(),
        ];
        command.extend(flags.iter().map(|f| (*f).to_owned()));
        spec.command = command;
        spec.env
            .insert("CONFORMANCE_MARK".to_owned(), "from the spec".to_owned());
        spec.workdir = bundle.clone();
        spec.bundle_path = bundle;
        spec.interpreter_path = self.python.clone();
        spec.env_path = self.env_path.clone();
        spec.space_data_path = self.layout.space_data(space);
        spec.space_id = space;
        spec.metadata.space_id = space;
        spec
    }
}

/// The check the suite uses for readiness.
pub fn ready_check() -> Check {
    Check {
        path: "/".to_owned(),
        expect_status: vec![200],
        timeout: Duration::from_secs(2),
    }
}

/// Probes until the instance is ready. Panics after `limit`.
pub async fn wait_ready<B: Backend>(backend: &B, instance: &InstanceRef, limit: Duration) {
    let deadline = Instant::now() + limit;
    let mut last = String::new();
    while Instant::now() < deadline {
        match backend.probe(instance, &ready_check()).await {
            ProbeResult::Passed => return,
            ProbeResult::Failed(reason) => last = reason,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("instance {instance} was not ready within {limit:?}: {last}");
}

/// One `GET` through `connect`. Returns the status and the body.
pub async fn http_get<B: Backend>(
    backend: &B,
    instance: &InstanceRef,
    path: &str,
) -> Result<(u16, String), String> {
    let mut stream = backend
        .connect(instance)
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let exchange = async {
        stream.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await?;
        Ok::<_, std::io::Error>(answer)
    };
    let answer = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .map_err(|_| "no answer within 10 seconds".to_owned())?
        .map_err(|e| format!("the exchange failed: {e}"))?;
    let text = String::from_utf8_lossy(&answer);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("not an HTTP answer: {text:?}"))?;
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("no status in {head:?}"))?;
    Ok((status, body.to_owned()))
}
