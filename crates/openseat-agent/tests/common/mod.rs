//! The rig of the agent's tests: an agent on one host with no cluster, a
//! test authority, Hub certificates, a launcher and applications.
#![allow(dead_code)]

use openseat_agent::pki::URI_INSTALLATION;
use openseat_agent::testkit::{Expect, Hub, HubCertSpec, HubIdentity, TestAuthority};
use openseat_agent::{AgentConfig, RunningAgent};
use openseat_shim::wire::{self, Frame};
use serde_json::{Map, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

pub const INSTANCE: &str = "inst-7";
pub const NONCE: &str = "9f3a0123456789abcdef0123456789ab";
pub const INSTALLATION: &str = "install-1";
pub const MEMBER: &str = "member-a";
pub const WAIT: Duration = Duration::from_secs(10);

pub struct Rig {
    pub dir: tempfile::TempDir,
    pub auth: TestAuthority,
    pub agent: RunningAgent,
    pub cfg: AgentConfig,
}

impl Rig {
    pub async fn new() -> Rig {
        Rig::with(|_| {}).await
    }

    pub async fn with(f: impl FnOnce(&mut AgentConfig)) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let auth = TestAuthority::new("test authority");
        let mut cfg = AgentConfig::new(INSTANCE, NONCE, INSTALLATION, vec![auth.pem()]);
        cfg.listen = "127.0.0.1:0".parse().unwrap();
        cfg.app_socket = dir.path().join("app.sock");
        cfg.launcher_socket = dir.path().join("agent.sock");
        cfg.log_dir = Some(dir.path().join("log"));
        cfg.launcher_timeout = Duration::from_secs(2);
        cfg.listener_poll = Duration::from_millis(300);
        f(&mut cfg);
        let agent = openseat_agent::start(cfg.clone()).await.unwrap();
        Rig {
            dir,
            auth,
            agent,
            cfg,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.agent.local_addr()
    }

    pub fn hub_cert(&self, member: &str) -> HubIdentity {
        self.auth.issue(&HubCertSpec::new(member, INSTALLATION))
    }

    /// What a Hub expects of the agent's certificate.
    pub fn expect(&self) -> Expect {
        Expect {
            instance: Some(INSTANCE.into()),
            nonce: Some(NONCE.into()),
            pin: None,
        }
    }

    /// A Hub connection with the first message answered by a `report`.
    pub async fn hub(&self, member: &str, epoch: u64) -> (Hub, Map<String, Value>) {
        let id = self.hub_cert(member);
        let mut hub = Hub::connect(self.addr(), Some(&id), self.expect())
            .await
            .unwrap();
        let r = hub
            .request(Hub::hello(INSTANCE, epoch, member))
            .await
            .unwrap();
        assert_eq!(r["type"], "report", "{r:?}");
        (hub, r)
    }

    pub fn app_sock(&self) -> PathBuf {
        self.cfg.app_socket.clone()
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir
            .path()
            .join("log")
            .join(openseat_agent::logs::LOG_NAME)
    }

    /// The launcher: connects, says hello, and returns the stream.
    pub async fn launcher(&self) -> UnixStream {
        let mut s = UnixStream::connect(&self.cfg.launcher_socket)
            .await
            .unwrap();
        openseat_agent::launcher::write_frame(
            &mut s,
            &Frame::Hello {
                version: wire::VERSION,
                pid: 1,
            },
        )
        .await
        .unwrap();
        s
    }
}

pub fn msg_type(m: &Map<String, Value>) -> &str {
    m.get("type").and_then(Value::as_str).unwrap_or("")
}

pub async fn read_launcher_frame(s: &mut UnixStream) -> Option<Frame> {
    tokio::time::timeout(WAIT, openseat_agent::launcher::read_frame(s))
        .await
        .expect("a frame in time")
        .expect("a frame")
}

/// Whether the launcher's socket has been closed by the agent: the next
/// read is an end of stream or an error.
pub async fn closed_by_agent(s: &mut UnixStream) -> bool {
    use tokio::io::AsyncReadExt;
    let mut b = [0u8; 8];
    matches!(
        tokio::time::timeout(WAIT, s.read(&mut b)).await,
        Ok(Ok(0)) | Ok(Err(_))
    )
}

/// An application that echoes bytes.
pub fn echo_app(path: PathBuf) {
    let l = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(s);
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
}

/// An application that accepts and never answers.
pub fn silent_app(path: PathBuf) {
    let l = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            held.push(s);
        }
    });
}

pub fn installation_uri() -> String {
    format!("{URI_INSTALLATION}{INSTALLATION}")
}
