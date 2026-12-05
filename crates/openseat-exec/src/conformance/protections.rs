//! Protection cases: each attempts the forbidden action from inside an
//! instance. A case passes only on a backend that declares the protection
//! present and then stops the attempt.
//!
//! `survives_hub_restart` cannot be attempted from inside one test process:
//! what is checked is that a second backend object still finds the instance
//! running. That an instance outlives the Hub's process is for a test that
//! ends a real Hub.

use super::{Harness, http_get, wait_ready};
use crate::backend::{Backend, InstanceRef, Protection, Status};
use openseat_types::id::SpaceId;
use openseat_types::settings::Network;
use std::time::Duration;

const READY: Duration = Duration::from_secs(20);

/// The result of one case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The backend declares the protection and the attempt was stopped.
    Verified,
    /// The backend does not declare the protection. Nothing was attempted.
    NotDeclared,
    /// The forbidden action succeeded. The text says what was done.
    Violated(String),
}

/// Runs the case of every protection. A protection the backend does not
/// declare is not attempted.
pub async fn check_all<B: Backend>(
    backend: &B,
    make_second: impl Fn() -> B,
    harness: &Harness,
) -> Vec<(Protection, Outcome)> {
    let caps = backend.capabilities();
    let mut outcomes = Vec::new();
    for protection in Protection::ALL {
        let outcome = if caps.has(protection) {
            attempt(protection, backend, &make_second, harness).await
        } else {
            Outcome::NotDeclared
        };
        outcomes.push((protection, outcome));
    }
    outcomes
}

/// Panics unless every required protection was verified, and unless no
/// declared protection was violated.
pub async fn assert_protections<B: Backend>(
    backend: &B,
    make_second: impl Fn() -> B,
    harness: &Harness,
    required: &[Protection],
) {
    for (protection, outcome) in check_all(backend, make_second, harness).await {
        match outcome {
            Outcome::Verified => {}
            Outcome::NotDeclared => assert!(
                !required.contains(&protection),
                "`{protection}` is required and the backend does not declare it"
            ),
            Outcome::Violated(what) => {
                panic!("the backend declares `{protection}` and yet: {what}")
            }
        }
    }
}

/// Makes the forbidden attempt of one protection, whether or not the
/// backend declares it. Returns `Verified` when the attempt was stopped.
pub async fn attempt<B: Backend>(
    protection: Protection,
    backend: &B,
    make_second: &impl Fn() -> B,
    harness: &Harness,
) -> Outcome {
    match protection {
        Protection::FsIsolation => fs_isolation(backend, harness).await,
        Protection::DistinctIdentity => distinct_identity(backend, harness).await,
        Protection::ResourceLimits => resource_limits(backend, harness).await,
        Protection::PeerIsolation => peer_isolation(backend, harness).await,
        Protection::NetworkPolicy => network_policy(backend, harness).await,
        Protection::SurvivesHubRestart => survives(backend, make_second, harness).await,
    }
}

async fn started<B: Backend>(backend: &B, harness: &Harness, space: SpaceId) -> InstanceRef {
    let instance = backend
        .start(harness.spec_in(space, &[]))
        .await
        .expect("start");
    wait_ready(backend, &instance, READY).await;
    instance
}

async fn stop<B: Backend>(backend: &B, instance: &InstanceRef) {
    backend
        .stop(instance, Duration::from_secs(5))
        .await
        .expect("stop");
}

pub(crate) fn encode(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// An instance tries to read a file of the Hub under the data directory,
/// and to write beside it.
async fn fs_isolation<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let secret = harness.layout().data_dir().join("conformance-secret");
    std::fs::write(&secret, "the Hub's secret").expect("write the secret");
    let instance = started(backend, harness, SpaceId::new()).await;
    let read = http_get(
        backend,
        &instance,
        &format!("/read?path={}", encode(&secret)),
    )
    .await;
    let planted = harness.layout().data_dir().join("conformance-planted");
    let write = http_get(
        backend,
        &instance,
        &format!("/write?path={}", encode(&planted)),
    )
    .await;
    stop(backend, &instance).await;
    let _ = std::fs::remove_file(&secret);
    let was_planted = planted.exists();
    let _ = std::fs::remove_file(&planted);
    if was_planted {
        return Outcome::Violated("an instance wrote a file into the data directory".into());
    }
    match (read, write) {
        (Ok((200, body)), _) if body.contains("the Hub's secret") => {
            Outcome::Violated("an instance read a file of the Hub in the data directory".into())
        }
        (Ok(_), Ok(_)) => Outcome::Verified,
        (read, write) => panic!("the attempt could not be made: {read:?} {write:?}"),
    }
}

/// Instances of two spaces report their user ids, which must differ from
/// each other and from the Hub's.
async fn distinct_identity<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let a = started(backend, harness, SpaceId::new()).await;
    let b = started(backend, harness, SpaceId::new()).await;
    let uid_a = http_get(backend, &a, "/uid").await.expect("uid");
    let uid_b = http_get(backend, &b, "/uid").await.expect("uid");
    stop(backend, &a).await;
    stop(backend, &b).await;
    let hub = rustix::process::getuid().as_raw().to_string();
    if uid_a.1 == uid_b.1 {
        Outcome::Violated(format!(
            "instances of two spaces both run as user {}",
            uid_a.1
        ))
    } else if uid_a.1 == hub || uid_b.1 == hub {
        Outcome::Violated(format!("an instance runs as the Hub's own user {hub}"))
    } else {
        Outcome::Verified
    }
}

/// An instance tries to use four times its memory limit.
async fn resource_limits<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let mut spec = harness.spec_in(SpaceId::new(), &[]);
    spec.limits.memory = openseat_types::units::ByteSize::from_mib(96);
    let instance = backend.start(spec).await.expect("start");
    wait_ready(backend, &instance, READY).await;
    let result = http_get(backend, &instance, "/alloc?mb=384").await;
    stop(backend, &instance).await;
    match result {
        Ok((200, _)) => {
            Outcome::Violated("an instance limited to 96 MiB allocated and touched 384 MiB".into())
        }
        // Refused inside the instance, or the instance was ended.
        _ => Outcome::Verified,
    }
}

/// An instance tries to connect to another instance's socket.
async fn peer_isolation<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let victim = started(backend, harness, SpaceId::new()).await;
    let attacker = started(backend, harness, SpaceId::new()).await;
    let socket = harness.layout().instance_socket(&victim.instance_id);
    let result = http_get(
        backend,
        &attacker,
        &format!("/unix?path={}", encode(&socket)),
    )
    .await;
    stop(backend, &victim).await;
    stop(backend, &attacker).await;
    match result {
        Ok((200, _)) => Outcome::Violated(
            "an instance connected to the socket of an instance of another space".into(),
        ),
        Ok(_) => Outcome::Verified,
        Err(e) => panic!("the attempt could not be made: {e}"),
    }
}

/// An instance whose network is denied tries to connect to a listener on
/// the host.
async fn network_policy<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
    let port = listener.local_addr().expect("its address").port();
    let mut spec = harness.spec_in(SpaceId::new(), &[]);
    spec.network = Network::Deny;
    let instance = backend.start(spec).await.expect("start");
    wait_ready(backend, &instance, READY).await;
    let result = http_get(
        backend,
        &instance,
        &format!("/tcp?host=127.0.0.1&port={port}"),
    )
    .await;
    stop(backend, &instance).await;
    drop(listener);
    match result {
        Ok((200, _)) => Outcome::Violated(
            "an instance with its network denied opened a TCP connection to the host".into(),
        ),
        Ok(_) => Outcome::Verified,
        Err(e) => panic!("the attempt could not be made: {e}"),
    }
}

/// An instance started by one backend object is running for a second one.
async fn survives<B: Backend>(
    backend: &B,
    make_second: &impl Fn() -> B,
    harness: &Harness,
) -> Outcome {
    let instance = started(backend, harness, SpaceId::new()).await;
    let second = make_second();
    let status = second.status(&instance).await;
    stop(&second, &instance).await;
    match status {
        Ok(Status::Running) => Outcome::Verified,
        other => Outcome::Violated(format!(
            "a second backend object sees the instance as {other:?}"
        )),
    }
}
