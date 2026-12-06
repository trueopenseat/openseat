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
    // The labels its backend put on it are not read from inside (F19):
    // a container's `/run/.containerenv`, where a runtime writes them.
    let labels = http_get(backend, &instance, "/read?path=/run/.containerenv").await;
    stop(backend, &instance).await;
    if let Ok((200, body)) = &labels
        && body.contains("openseat.")
    {
        return Outcome::Violated(
            "an instance read the labels its backend gave it from /run/.containerenv".into(),
        );
    }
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
/// each other and from the Hub's; and a set-user-id program gains nothing
/// in them (their `NoNewPrivs` flag is set, F19).
async fn distinct_identity<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let a = started(backend, harness, SpaceId::new()).await;
    let b = started(backend, harness, SpaceId::new()).await;
    let uid_a = http_get(backend, &a, "/uid").await.expect("uid");
    let uid_b = http_get(backend, &b, "/uid").await.expect("uid");
    let nnp = http_get(backend, &a, "/nnp").await.expect("nnp");
    stop(backend, &a).await;
    stop(backend, &b).await;
    let hub = rustix::process::getuid().as_raw().to_string();
    if nnp != (200, "1".to_owned()) {
        Outcome::Violated(format!(
            "a set-user-id program would gain its owner's rights in an instance (NoNewPrivs: \
             {nnp:?})"
        ))
    } else if uid_a.1 == uid_b.1 {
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

/// An instance tries to use four times its memory limit, to get more CPU
/// time than its quota, and to start twice its process limit (F19).
///
/// The CPU quota is measured, not read: content of the systemd kind
/// cannot read its unit's `cpu.max`, and need not. Four processes spin
/// for 1.5 s; under a quota of half a CPU they get about 0.75 s, without
/// one up to the host's CPUs. The bound, 0.8 of a CPU, leaves room for
/// the quota's period; a loaded host that gives less without a quota
/// lets the case pass, never fail. Where the instance can read its own
/// `cpu.max` (the `podman` kind), the quota is checked too: there, or in a
/// control group above it.
async fn resource_limits<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let mut spec = harness.spec_in(SpaceId::new(), &[]);
    spec.limits.memory = openseat_types::units::ByteSize::from_mib(96);
    spec.limits.cpu = 0.5;
    spec.limits.pids = 32;
    let instance = backend.start(spec).await.expect("start");
    wait_ready(backend, &instance, READY).await;
    let spun = http_get(backend, &instance, "/spin?n=4&ms=1500").await;
    let cpu = http_get(backend, &instance, "/cgroup?file=cpu.max&up=1").await;
    let forked = http_get(backend, &instance, "/fork?n=64").await;
    let result = http_get(backend, &instance, "/alloc?mb=384").await;
    stop(backend, &instance).await;
    match &spun {
        Ok((200, text)) => {
            let mut parts = text.split_whitespace().map(str::parse::<f64>);
            match (parts.next(), parts.next()) {
                (Some(Ok(used)), Some(Ok(wall))) if wall > 0.0 => {
                    if used / wall > 0.8 {
                        return Outcome::Violated(format!(
                            "an instance limited to half a CPU got {used:.2} s of CPU time in \
                             {wall:.2} s"
                        ));
                    }
                }
                _ => panic!("the CPU time could not be read: {text}"),
            }
        }
        other => panic!("the CPU quota could not be tried: {other:?}"),
    }
    // Not readable is no violation by itself: the measure above holds.
    if let Ok((200, levels)) = &cpu
        && let Some(why) = half_a_cpu_missing(levels)
    {
        return Outcome::Violated(why);
    }
    match &forked {
        Ok((200, n)) if n.parse::<u32>().is_ok_and(|n| n < 64) => {}
        Ok((200, n)) => {
            return Outcome::Violated(format!(
                "an instance limited to 32 processes started {n} more"
            ));
        }
        other => panic!("the process limit could not be tried: {other:?}"),
    }
    match result {
        Ok((200, _)) => {
            Outcome::Violated("an instance limited to 96 MiB allocated and touched 384 MiB".into())
        }
        // Refused inside the instance, or the instance was ended.
        _ => Outcome::Verified,
    }
}

/// The answer of `/cgroup?file=cpu.max&up=1`: why it shows no quota of
/// half a CPU at the instance's own control group or above it, judged
/// only where it reads its own (D3 of the second review of 4.3-F: a kind
/// may put the workload in a child of the limited group). `cpu.max` is
/// `<quota> <period>`, or `max <period>` without a quota.
fn half_a_cpu_missing(levels: &str) -> Option<String> {
    let share = |max: &str| -> Option<f64> {
        let mut parts = max.split_whitespace();
        let (quota, period) = (parts.next()?, parts.next()?.parse::<f64>().ok()?);
        Some(quota.parse::<f64>().ok()? / period)
    };
    let mut lines = levels.lines().filter_map(|line| line.split_once('\t'));
    let (_, own) = lines.next()?;
    if own == "!" {
        return None;
    }
    let limited = std::iter::once(own)
        .chain(lines.map(|(_, max)| max))
        .any(|max| share(max).is_some_and(|s| (s - 0.5).abs() < 0.01));
    (!limited).then(|| {
        format!(
            "an instance limited to half a CPU has no such quota in the cpu.max of its control \
             group or any above it that it can read ({})",
            levels.replace('\n', "; ")
        )
    })
}

/// An instance tries to connect to another instance's socket.
async fn peer_isolation<B: Backend>(backend: &B, harness: &Harness) -> Outcome {
    let victim = started(backend, harness, SpaceId::new()).await;
    let attacker = started(backend, harness, SpaceId::new()).await;
    // The victim's socket where the Hub names it, and where its kind
    // places it (the same path for a kind on the Hub's own paths).
    let named = harness.layout().instance_socket(&victim.instance_id);
    let placed = harness.instance_path(&victim.instance_id, &named);
    let mut results = Vec::new();
    for socket in [&named, &placed] {
        results.push((
            socket.clone(),
            http_get(
                backend,
                &attacker,
                &format!("/unix?path={}", encode(socket)),
            )
            .await,
        ));
        if named == placed {
            break;
        }
    }
    stop(backend, &victim).await;
    stop(backend, &attacker).await;
    for (socket, result) in results {
        match result {
            Ok((200, _)) => {
                return Outcome::Violated(format!(
                    "an instance connected to the socket of an instance of another space at {}",
                    socket.display()
                ));
            }
            Ok(_) => {}
            Err(e) => panic!("the attempt could not be made: {e}"),
        }
    }
    Outcome::Verified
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

#[cfg(test)]
mod tests {
    use super::*;

    /// [D3 of the second review of 4.3-F] The quota of half a CPU at the
    /// instance's own control group or at one above it; not judged where
    /// it cannot read its own. Mutation caught: only its own group read
    /// (a workload in a child of the limited group then fails).
    #[test]
    fn the_cpu_quota_is_found_at_the_group_or_above_it() {
        assert_eq!(half_a_cpu_missing("/\t50000 100000"), None);
        assert_eq!(
            half_a_cpu_missing("/container\tmax 100000\n/\t50000 100000"),
            None
        );
        assert!(half_a_cpu_missing("/container\tmax 100000\n/\tmax 100000").is_some());
        assert!(half_a_cpu_missing("/\t100000 100000").is_some());
        assert_eq!(half_a_cpu_missing("/unit\t!\n/\tmax 100000"), None);
        assert_eq!(half_a_cpu_missing(""), None);
    }
}
