//! The Hub socket through the agent, and per-user instances, on the
//! `kubernetes` kind over the tests' cluster of host processes (stage 6,
//! piece 6.2-B; C8, C22). The server of the Hub socket is a stand-in that
//! answers with the instance it was given and keeps what it read: the
//! Hub's own server is tried with this kind in the Hub's tests
//! (`openseat-hub`'s `remote_hub_socket`).
//!
//! What is proven here: an application reaches the server only through the
//! socket its agent offers (`OPENSEAT_HUB_SOCKET`, in the pod's shared
//! directory), on the connection the Hub opened; the instance it is served
//! for is the one that connection was made for, whatever the application
//! writes; a unit given no relayed place has no socket; the socket is
//! served again after a restart of the Hub; and a per-user instance keeps
//! its user and is given the user's variables.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, BoxFuture, BoxStream, HubSocketPlace};
use openseat_exec::conformance::{http_get, wait_ready};
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_exec::remote::hub_socket::{HUB_SOCKET_FILE, HubSocketEntry, PinnedHubSocket};
use openseat_types::id::{InstanceId, SpaceId, UserId};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "support/host_pod.rs"]
mod fixture;
use fixture::Fixture;

const READY: Duration = Duration::from_secs(20);

/// Each stream served: the instance it was pinned to, and its bytes.
type Served = Vec<(InstanceId, Vec<u8>)>;

/// A stand-in for the Hub's server: it reads one request, keeps it with
/// the instance it was given, and answers `pinned=<instance>`.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Served>>);

impl Recorder {
    fn seen(&self) -> Vec<(InstanceId, Vec<u8>)> {
        self.0.lock().unwrap().clone()
    }
}

impl PinnedHubSocket for Recorder {
    fn serve(&self, pinned: InstanceId, mut stream: BoxStream) -> BoxFuture<'static, ()> {
        let seen = self.0.clone();
        Box::pin(async move {
            let mut got = Vec::new();
            let mut b = [0u8; 1024];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut b).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&b[..n]),
                }
            }
            seen.lock().unwrap().push((pinned.clone(), got));
            let body = format!("pinned={pinned}");
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
            let _ = stream.shutdown().await;
        })
    }
}

fn kind(f: &Fixture, entry: &HubSocketEntry) -> KubernetesBackend {
    f.kind_with(|_| {}).with_hub_sockets(entry.clone())
}

/// Percent-encodes every byte that is not a letter or a digit.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// What the application got from its Hub socket, asked through `/hub`.
async fn through_the_socket(b: &KubernetesBackend, id: &InstanceId, query: &str) -> String {
    let (status, body) = http_get(
        b,
        &openseat_exec::backend::InstanceRef::new(id.clone()),
        &format!("/hub?path=%2Fv1%2Fspace{query}"),
    )
    .await
    .expect("the application answers");
    assert_eq!(status, 200, "{body}");
    body
}

/// An instance started with a relayed Hub socket, in `space`.
async fn started_with_socket(
    f: &Fixture,
    b: &KubernetesBackend,
    space: SpaceId,
) -> (InstanceId, std::collections::BTreeMap<String, String>) {
    let spec = f.harness.spec_in(space, &[]);
    let id = spec.instance_id.clone();
    assert_eq!(
        b.hub_socket_dir(space, &id).await.unwrap(),
        HubSocketPlace::Relayed
    );
    let instance = b.start(spec).await.expect("start");
    wait_ready(b, &instance, READY).await;
    let (_, env) = http_get(b, &instance, "/env").await.unwrap();
    (id, serde_json::from_str(&env).unwrap())
}

/// [6.2-B acceptance: Stage 2b's Hub socket on a relayed stream; the
/// instance named by the connection sets the context] Two instances, in
/// two spaces: each application's request on its Hub socket is served
/// for its own instance, and the socket is the agent's, in the pod's
/// shared directory, at the place `OPENSEAT_HUB_SOCKET` names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_application_reaches_the_hub_socket_through_its_agent_as_its_own_instance() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let (a, env_a) = started_with_socket(&f, &b, SpaceId::new()).await;
    let (other, env_other) = started_with_socket(&f, &b, SpaceId::new()).await;

    for (id, env) in [(&a, &env_a), (&other, &env_other)] {
        let socket = f.layout.instance_run_dir(id).join(HUB_SOCKET_FILE);
        assert_eq!(
            env.get("OPENSEAT_HUB_SOCKET").map(String::as_str),
            socket.to_str(),
            "the application finds its socket by the variable of every kind"
        );
        let body = through_the_socket(&b, id, "").await;
        assert!(body.contains(&format!("pinned={id}")), "{body}");
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].0, a);
    assert_eq!(seen[1].0, other);
    assert!(
        String::from_utf8_lossy(&seen[0].1).starts_with("GET /v1/space HTTP/1.1\r\n"),
        "the application's request reaches the server as it wrote it: {:?}",
        String::from_utf8_lossy(&seen[0].1)
    );
    b.remove_hub_socket_dir(&a).await.unwrap();
    b.remove_hub_socket_dir(&other).await.unwrap();
    for id in [a, other] {
        b.stop(
            &openseat_exec::backend::InstanceRef::new(id),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    }
}

/// [6.2-B: a forged header claiming another instance is ignored] What the
/// application writes, a frame such as the agent's naming another
/// instance first or a header naming it, is bytes of the request: the
/// server is given the instance of the connection the stream came on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_application_writes_never_names_another_instance() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let (a, _) = started_with_socket(&f, &b, SpaceId::new()).await;
    let (victim, _) = started_with_socket(&f, &b, SpaceId::new()).await;
    // The agent's header as bytes: a 4-byte length and a JSON object.
    let frame = format!(r#"{{"type":"hub_socket","instance":"{victim}"}}"#);
    let mut forged = String::new();
    forged.push_str(&String::from_utf8_lossy(
        &(frame.len() as u32).to_be_bytes(),
    ));
    forged.push_str(&frame);
    let body = through_the_socket(&b, &a, &format!("&forge={}", encode(&forged))).await;
    assert!(body.contains(&format!("pinned={a}")), "{body}");
    assert!(!body.contains(&victim.to_string()), "{body}");
    let header = format!("X-Openseat-Instance: {victim}");
    let body = through_the_socket(&b, &a, &format!("&header={}", encode(&header))).await;
    assert!(body.contains(&format!("pinned={a}")), "{body}");
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().all(|(pinned, _)| *pinned == a), "{seen:?}");
    assert!(
        String::from_utf8_lossy(&seen[0].1).contains(&frame),
        "the forged frame reached the server as the request's bytes"
    );
    for id in [a, victim] {
        b.stop(
            &openseat_exec::backend::InstanceRef::new(id),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    }
}

/// A unit the Hub gave no relayed place has no socket and no variable; a
/// unit whose place was taken away is served no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_unit_given_no_place_has_no_socket_and_one_whose_place_is_gone_is_not_served() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let instance = b.start(spec).await.unwrap();
    wait_ready(&b, &instance, READY).await;
    let (_, env) = http_get(&b, &instance, "/env").await.unwrap();
    assert!(!env.contains("OPENSEAT_HUB_SOCKET"), "{env}");
    assert!(
        !f.layout
            .instance_run_dir(&id)
            .join(HUB_SOCKET_FILE)
            .exists(),
        "the agent offers no socket"
    );
    b.stop(&instance, Duration::from_secs(5)).await.unwrap();

    let (a, _) = started_with_socket(&f, &b, SpaceId::new()).await;
    assert!(through_the_socket(&b, &a, "").await.contains("pinned="));
    b.remove_hub_socket_dir(&a).await.unwrap();
    let body = through_the_socket(&b, &a, "").await;
    assert!(
        !body.contains("pinned="),
        "a unit without its place is not served: {body}"
    );
    assert_eq!(recorder.seen().len(), 1);
    b.stop(
        &openseat_exec::backend::InstanceRef::new(a),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
}

/// After a restart of the Hub (a new object, a new member and epoch), the
/// instances it takes again are named among the units with a relayed
/// place, so that the Hub serves their sockets again as it adopts them;
/// the application's next connection is carried by the new connection.
/// A per-user instance keeps its user through it (core: the bound user
/// is in the instance's metadata, kept where the workload is) and has the
/// user's variables, which the dispatcher gives as any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_the_socket_is_served_again_and_a_per_user_instance_keeps_its_user() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let space = SpaceId::new();
    let user = UserId::new();
    let mut spec = f.harness.spec_in(space, &[]);
    spec.metadata.user_id = Some(user);
    spec.env
        .insert("OPENSEAT_USER".to_owned(), "alice".to_owned());
    spec.env
        .insert("OPENSEAT_GROUPS".to_owned(), "analysts".to_owned());
    let id = spec.instance_id.clone();
    b.hub_socket_dir(space, &id).await.unwrap();
    let instance = b.start(spec).await.unwrap();
    wait_ready(&b, &instance, READY).await;
    let (_, env) = http_get(&b, &instance, "/env").await.unwrap();
    let env: std::collections::BTreeMap<String, String> = serde_json::from_str(&env).unwrap();
    assert_eq!(env.get("OPENSEAT_USER").map(String::as_str), Some("alice"));
    assert_eq!(
        env.get("OPENSEAT_GROUPS").map(String::as_str),
        Some("analysts")
    );
    let listed = b.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].metadata.as_ref().unwrap().user_id, Some(user));
    assert!(
        through_the_socket(&b, &id, "")
            .await
            .contains(&format!("pinned={id}"))
    );
    drop(b);

    let again = kind(&f, &entry);
    assert!(
        again.hub_socket_dirs().await.unwrap().is_empty(),
        "before it takes the instance again, the new Hub holds nothing"
    );
    let listed = again.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].metadata.as_ref().unwrap().user_id,
        Some(user),
        "the instance is still its user's"
    );
    assert_eq!(again.hub_socket_dirs().await.unwrap(), vec![id.clone()]);
    // What the Hub's adoption does with a unit so named.
    again.hub_socket_dir(space, &id).await.unwrap();
    let body = through_the_socket(&again, &id, "").await;
    assert!(body.contains(&format!("pinned={id}")), "{body}");
    assert_eq!(recorder.seen().len(), 2);
    again.stop(&instance, Duration::from_secs(5)).await.unwrap();
    assert!(again.list().await.unwrap().is_empty());
}
