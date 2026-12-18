//! The fence at the API (stage 6, piece 6.4-J; C96 (3)), against a model
//! of the cluster that holds pods with `resourceVersion`s, the floor's
//! ConfigMap, and the chart's policy as the chart writes it: for the Hub's
//! account, an epoch below the floor or none refuses a create or an update,
//! an update may change nothing but the two annotations (members of one
//! database have different epochs and may claim each other's pods), and a
//! delete holds only with the UID and the version it names. What is proven is the Hub's
//! side: what it sends, in which order, and what it does with each
//! refusal. That the real API server evaluates the chart's CEL as the model
//! does is shown by `tests/cluster/kubernetes/chart-tests.sh` on a cluster.

#[path = "support/kube.rs"]
mod kube;
#[path = "support/kube_api.rs"]
mod kube_api;

use kube::settings;
use kube_api::{Api, Asked, Reply};
use openseat_exec::kubernetes::KubeCluster;
use openseat_exec::kubernetes::client::{ApiClient, ApiConfig};
use openseat_exec::kubernetes::fence::{
    ANNOTATION_CLAIM, ANNOTATION_EPOCH, FLOOR_MARK, NO_EPOCH_MARK, pod_epoch,
};
use openseat_exec::remote::cluster::{Cluster, ClusterError};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NS: &str = "openseat-content";
const FLOOR_NAME: &str = "openseat-epoch-floor";

#[derive(Default)]
struct World {
    next_version: u64,
    floor: i64,
    floor_version: u64,
    pods: BTreeMap<String, Value>,
    /// Requests the model refused, by what it said.
    refused: Vec<String>,
    /// The deletes it accepted, with the version each named.
    deleted: Vec<(String, Option<String>, Option<String>)>,
}

type Shared = Arc<Mutex<World>>;

fn status(code: u16, reason: &str, message: &str) -> Reply {
    Reply::Json(
        code,
        json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": reason,
            "message": message, "code": code})
        .to_string(),
    )
}

fn not_found(name: &str) -> Reply {
    Reply::Json(
        404,
        json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
            "reason": "NotFound", "message": format!("pods \"{name}\" not found"),
            "details": {"name": name, "kind": "pods"}, "code": 404})
        .to_string(),
    )
}

fn forbidden(w: &mut World, message: &str) -> Reply {
    let text = format!(
        "pods \"p\" is forbidden: ValidatingAdmissionPolicy 'x-epoch-fence' with binding 'x-epoch-fence' \
         denied request: {message}"
    );
    w.refused.push(text.clone());
    status(403, "Forbidden", &text)
}

fn epoch_text(pod: &Value) -> Option<i64> {
    pod_epoch(pod)
}

/// The model of the chart's policy for a create or an update of a pod by
/// the Hub's account: `None` admits it.
fn policy(w: &World, new: &Value, old: Option<&Value>) -> Option<String> {
    let Some(epoch) = epoch_text(new) else {
        return Some(format!("the pod {NO_EPOCH_MARK}"));
    };
    if epoch < w.floor {
        return Some(format!("the pod's epoch is {FLOOR_MARK} of {FLOOR_NAME}"));
    }
    if let Some(old) = old
        && (new["spec"] != old["spec"] || new["metadata"]["labels"] != old["metadata"]["labels"])
    {
        return Some(
            "the Hub's account may change a pod's epoch and claim annotations only".into(),
        );
    }
    None
}

fn model(world: Shared) -> impl Fn(&Asked, usize) -> Reply + Send + Sync + 'static {
    move |asked, _| {
        let mut w = world.lock().unwrap();
        let path = asked.path().to_owned();
        let pods = format!("/api/v1/namespaces/{NS}/pods");
        let floor_path = format!("/api/v1/namespaces/{NS}/configmaps/{FLOOR_NAME}");
        if path == floor_path {
            match asked.method.as_str() {
                "GET" => {
                    return Reply::Json(
                        200,
                        json!({"kind": "ConfigMap", "metadata": {"name": FLOOR_NAME,
                            "resourceVersion": w.floor_version.to_string()},
                            "data": {"floor": w.floor.to_string()}})
                        .to_string(),
                    );
                }
                "PATCH" => {
                    let patch = asked.json();
                    let version = patch["metadata"]["resourceVersion"].as_str().unwrap_or("");
                    if version != w.floor_version.to_string() {
                        return status(409, "Conflict", "the object has been modified");
                    }
                    let to: i64 = patch["data"]["floor"]
                        .as_str()
                        .and_then(|t| t.parse().ok())
                        .unwrap_or(-1);
                    if to < w.floor {
                        let text = format!("the {FLOOR_MARK} is only raised");
                        w.refused.push(text.clone());
                        return status(403, "Forbidden", &text);
                    }
                    w.floor = to;
                    w.floor_version += 1;
                    return Reply::Json(200, json!({"kind": "ConfigMap"}).to_string());
                }
                _ => {}
            }
        }
        if asked.method == "POST" && path == pods {
            let pod = asked.json();
            if let Some(why) = policy(&w, &pod, None) {
                return forbidden(&mut w, &why);
            }
            if asked.query("dryRun").is_some() {
                return Reply::Json(201, pod.to_string());
            }
            let name = pod["metadata"]["name"].as_str().unwrap().to_owned();
            w.next_version += 1;
            let mut stored = pod.clone();
            stored["metadata"]["uid"] = json!(format!("uid-{name}"));
            stored["metadata"]["resourceVersion"] = json!(w.next_version.to_string());
            w.pods.insert(name, stored.clone());
            return Reply::Json(201, stored.to_string());
        }
        if let Some(name) = path.strip_prefix(&format!("{pods}/")) {
            let name = name.to_owned();
            match asked.method.as_str() {
                "GET" => {
                    return match w.pods.get(&name) {
                        Some(pod) => Reply::Json(200, pod.to_string()),
                        None => not_found(&name),
                    };
                }
                "PATCH" => {
                    let Some(old) = w.pods.get(&name).cloned() else {
                        return not_found(&name);
                    };
                    let patch = asked.json();
                    let version = patch["metadata"]["resourceVersion"].as_str().unwrap_or("");
                    if version != old["metadata"]["resourceVersion"].as_str().unwrap_or("-") {
                        return status(409, "Conflict", "the object has been modified");
                    }
                    let mut new = old.clone();
                    for (k, v) in patch["metadata"]["annotations"].as_object().unwrap() {
                        new["metadata"]["annotations"][k] = v.clone();
                    }
                    if let Some(why) = policy(&w, &new, Some(&old)) {
                        return forbidden(&mut w, &why);
                    }
                    w.next_version += 1;
                    new["metadata"]["resourceVersion"] = json!(w.next_version.to_string());
                    w.pods.insert(name, new.clone());
                    return Reply::Json(200, new.to_string());
                }
                "DELETE" => {
                    let Some(old) = w.pods.get(&name).cloned() else {
                        return not_found(&name);
                    };
                    let options = asked.json();
                    let pre = &options["preconditions"];
                    let uid = pre["uid"].as_str().map(str::to_owned);
                    let version = pre["resourceVersion"].as_str().map(str::to_owned);
                    if uid.as_deref().is_some_and(|u| u != old["metadata"]["uid"]) {
                        return status(409, "Conflict", "Precondition failed: UID");
                    }
                    if version
                        .as_deref()
                        .is_some_and(|v| v != old["metadata"]["resourceVersion"])
                    {
                        return status(409, "Conflict", "Precondition failed: ResourceVersion");
                    }
                    w.pods.remove(&name);
                    w.deleted.push((name, uid, version));
                    return Reply::Json(
                        200,
                        json!({"kind": "Status", "status": "Success"}).to_string(),
                    );
                }
                _ => {}
            }
        }
        status(403, "Forbidden", "the account may not do this")
    }
}

struct Hub {
    cluster: KubeCluster,
    client: Arc<ApiClient>,
}

fn hub(api: &Api, floor_name: Option<&str>) -> Hub {
    let mut s = settings();
    s.epoch_floor = floor_name.map(str::to_owned);
    let cfg = ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), NS)
    };
    let client = Arc::new(ApiClient::new(cfg));
    Hub {
        cluster: KubeCluster::new(Arc::clone(&client), s),
        client,
    }
}

fn pod(name: &str) -> Value {
    json!({"apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": name, "labels": {"openseat.io/instance": name},
            "annotations": {"openseat.io/spec-hash": "abc"}},
        "spec": {"containers": [{"name": "agent", "image": "x"}]}})
}

fn world(floor: i64) -> Shared {
    Arc::new(Mutex::new(World {
        next_version: 100,
        floor,
        floor_version: 1,
        ..World::default()
    }))
}

/// [6.4-J, C96 (3)] Every pod a Hub makes carries the epoch it computed,
/// the epoch is set once and never lowered, and a pod made before the epoch
/// is known is stamped with none.
#[tokio::test]
async fn a_pod_the_hub_makes_carries_its_epoch() {
    let w = world(0);
    let api = Api::plain(model(w.clone())).await;
    let h = hub(&api, Some(FLOOR_NAME));
    // Not known yet: nothing is stamped (and the policy would refuse it).
    let err = h.client.create_pod(&pod("a"), false).await.unwrap_err();
    assert!(err.to_string().contains(NO_EPOCH_MARK), "{err}");
    h.cluster.epoch_known(5_000);
    h.cluster.epoch_known(4_000);
    let made = h.client.create_pod(&pod("a"), false).await.unwrap();
    assert_eq!(pod_epoch(&made), Some(5_000), "never lowered");
    // The pod that was planned is not changed by it.
    assert!(
        pod("a")["metadata"]["annotations"]
            .get(ANNOTATION_EPOCH)
            .is_none()
    );
}

/// [6.4-J, C96 (3)] A delete claims the pod first, with the version it
/// read, and deletes with the UID and the version the claim answered: the
/// order is read, claim, delete, and the delete names both.
#[tokio::test]
async fn a_delete_claims_the_pod_and_names_the_version_the_claim_answered() {
    let w = world(0);
    let api = Api::plain(model(w.clone())).await;
    let h = hub(&api, Some(FLOOR_NAME));
    h.cluster.epoch_known(5_000);
    let made = h.client.create_pod(&pod("a"), false).await.unwrap();
    let uid = made["metadata"]["uid"].as_str().unwrap().to_owned();
    h.cluster.delete("a", Some(&uid)).await.unwrap();
    let w = w.lock().unwrap();
    assert!(w.pods.is_empty());
    let (name, got_uid, version) = w.deleted[0].clone();
    assert_eq!(name, "a");
    assert_eq!(got_uid.as_deref(), Some(uid.as_str()));
    // The claim bumped the version: not the one the create answered.
    assert_ne!(
        version.as_deref(),
        made["metadata"]["resourceVersion"].as_str()
    );
    drop(w);
    let methods: Vec<String> = api
        .asked()
        .iter()
        .filter(|a| a.path().ends_with("/pods/a"))
        .map(|a| a.method.clone())
        .collect();
    assert_eq!(methods, ["GET", "PATCH", "DELETE"]);
    let claim = api
        .asked()
        .into_iter()
        .find(|a| a.method == "PATCH")
        .unwrap();
    let body = claim.json();
    assert_eq!(body["metadata"]["annotations"][ANNOTATION_EPOCH], "5000");
    assert!(body["metadata"]["annotations"][ANNOTATION_CLAIM].is_string());
    assert_eq!(
        claim.headers.get("content-type").map(String::as_str),
        Some("application/merge-patch+json")
    );
}

/// [6.4-J, C96 (3)] Without the fence on the entry a delete is what it was
/// before the fence: conditioned on the UID alone, one DELETE, nothing read
/// or patched, whatever the epoch is.
#[tokio::test]
async fn a_delete_without_the_fence_names_the_uid_alone_and_asks_nothing_else() {
    let w = world(0);
    let api = Api::plain(model(w.clone())).await;
    let h = hub(&api, None);
    h.cluster.epoch_known(5_000);
    let made = h.client.create_pod(&pod("a"), false).await.unwrap();
    let uid = made["metadata"]["uid"].as_str().unwrap().to_owned();
    let before = api.asked().len();
    h.cluster.delete("a", Some(&uid)).await.unwrap();
    let asked = api.asked();
    let after: Vec<&str> = asked[before..].iter().map(|a| a.method.as_str()).collect();
    assert_eq!(after, ["DELETE"]);
    let w = w.lock().unwrap();
    assert_eq!(w.deleted[0].1.as_deref(), Some(uid.as_str()));
    assert_eq!(w.deleted[0].2, None, "no version: the UID alone");
}

/// [6.4-J, C96 (3)] A pod that changed between the read and the delete (the
/// kubelet's status) is read again; a pod that keeps changing is not
/// deleted and the Hub is told to try later (not that the pod is another's).
#[tokio::test]
async fn a_pod_that_keeps_changing_is_not_deleted_and_is_tried_again_later() {
    let w = world(0);
    let api = Api::plain(model(w.clone())).await;
    let h = hub(&api, Some(FLOOR_NAME));
    h.cluster.epoch_known(5_000);
    let made = h.client.create_pod(&pod("a"), false).await.unwrap();
    let uid = made["metadata"]["uid"].as_str().unwrap().to_owned();
    // A pod whose version moves at every read: the delete's version is
    // always stale.
    let w2 = w.clone();
    let api2 = Api::plain(move |asked, n| {
        if asked.method == "GET" {
            let mut w = w2.lock().unwrap();
            w.next_version += 1;
            let v = w.next_version.to_string();
            let pod = w.pods.get_mut("a").unwrap();
            let reply = Reply::Json(200, pod.to_string());
            pod["metadata"]["resourceVersion"] = json!(v);
            return reply;
        }
        model(w2.clone())(asked, n)
    })
    .await;
    let h2 = hub(&api2, Some(FLOOR_NAME));
    h2.cluster.epoch_known(5_000);
    let err = h2.cluster.delete("a", Some(&uid)).await.unwrap_err();
    assert!(
        matches!(&err, ClusterError::Unavailable(m) if m.contains("changed under")),
        "{err:?}"
    );
    assert!(w.lock().unwrap().pods.contains_key("a"));
    drop(h);
}

/// [6.4-J, C96 (3)] A zombie: its epoch is below the floor another Hub
/// raised. Its create and its delete are refused by the cluster, the pod
/// stays, and both refusals are the stand-down's, not any other failure.
#[tokio::test]
async fn a_hub_below_the_floor_can_neither_make_nor_delete_a_pod() {
    let w = world(0);
    let api = Api::plain(model(w.clone())).await;
    let live = hub(&api, Some(FLOOR_NAME));
    let zombie = hub(&api, Some(FLOOR_NAME));
    zombie.cluster.epoch_known(5_000);
    live.cluster.epoch_known(9_000);
    let made = live.client.create_pod(&pod("a"), false).await.unwrap();
    let uid = made["metadata"]["uid"].as_str().unwrap().to_owned();
    // The live Hub started alone and raised the floor.
    assert_eq!(live.cluster.raise_floor(9_000).await.unwrap(), Some(9_000));
    // The zombie's create is refused for the floor.
    let create = zombie
        .cluster
        .create(
            &kube::plan(openseat_exec::kubernetes::pod::PodKind::Service),
            &pod("b"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&create, ClusterError::Fenced(m) if m.contains(FLOOR_MARK)),
        "{create:?}"
    );
    // Its delete of the live Hub's pod is refused at the claim, and the
    // pod is there, with the live Hub's epoch.
    let delete = zombie.cluster.delete("a", Some(&uid)).await.unwrap_err();
    assert!(
        matches!(&delete, ClusterError::Fenced(m) if m.contains(FLOOR_MARK)),
        "{delete:?}"
    );
    let w = w.lock().unwrap();
    assert!(w.deleted.is_empty());
    assert_eq!(pod_epoch(&w.pods["a"]), Some(9_000), "still the live Hub's");
}

/// [6.4-J, C96 (3)] Members of one database have different epochs (a joiner
/// is always later than the member that began): the one that outlives the
/// other claims its pods and stops them. The policy does not judge a claim
/// by the epoch the pod carries; only the floor fences.
#[tokio::test]
async fn a_member_adopts_and_stops_the_pods_of_another_member_with_a_higher_epoch() {
    let w = world(5_000);
    let api = Api::plain(model(w.clone())).await;
    let a = hub(&api, Some(FLOOR_NAME));
    let b = hub(&api, Some(FLOOR_NAME));
    a.cluster.epoch_known(5_000);
    b.cluster.epoch_known(9_000);
    // B joined later and made the pod; B is gone, and A takes its row.
    let made = b.client.create_pod(&pod("a"), false).await.unwrap();
    let uid = made["metadata"]["uid"].as_str().unwrap().to_owned();
    a.cluster.claim("a", Some(&uid)).await.unwrap();
    assert_eq!(pod_epoch(&w.lock().unwrap().pods["a"]), Some(5_000));
    a.cluster.delete("a", Some(&uid)).await.unwrap();
    let w = w.lock().unwrap();
    assert!(w.pods.is_empty(), "the pod was stopped");
    assert!(w.refused.is_empty(), "{:?}", w.refused);
}

/// [6.4-J, C96 (3)] With the fence on and the epoch not computed yet, no
/// pod is made, claimed or deleted, and nothing is sent: it is `Unavailable`
/// (try later), not a stand-down.
#[tokio::test]
async fn without_an_epoch_nothing_is_sent_and_nothing_stands_down() {
    let w = world(0);
    let api = Api::plain(model(w.clone())).await;
    let h = hub(&api, Some(FLOOR_NAME));
    let made = h
        .cluster
        .create(
            &kube::plan(openseat_exec::kubernetes::pod::PodKind::Service),
            &pod("a"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&made, ClusterError::Unavailable(m) if m.contains("epoch")),
        "{made:?}"
    );
    let deleted = h.cluster.delete("a", Some("u")).await.unwrap_err();
    assert!(
        matches!(&deleted, ClusterError::Unavailable(_)),
        "{deleted:?}"
    );
    let claimed = h.cluster.claim("a", Some("u")).await.unwrap_err();
    assert!(
        matches!(&claimed, ClusterError::Unavailable(_)),
        "{claimed:?}"
    );
    assert!(api.asked().is_empty(), "no request was sent");
    // A pod that did reach the policy without an epoch is refused in the
    // policy's own words, and that is no floor: not a stand-down.
    let direct = h.client.create_pod(&pod("b"), false).await.unwrap_err();
    assert!(matches!(
        openseat_exec::kubernetes::mapping::create_error(direct),
        ClusterError::Unavailable(m) if m.contains(NO_EPOCH_MARK)
    ));
}

/// [6.4-J, C96 (3)] Only the policy `*-epoch-fence`'s own report, as a 403,
/// is the fence: a 422 that echoes the words, and the floor guard's refusal
/// of a ConfigMap, stand nothing down.
#[tokio::test]
async fn a_refusal_that_only_says_the_words_stands_nothing_down() {
    use openseat_exec::kubernetes::mapping::{call_error, create_error};
    let api = Api::plain(|asked, _| {
        if asked.method == "POST" {
            return status(
                422,
                "Invalid",
                &format!("metadata.name: Invalid value: \"{FLOOR_MARK}\""),
            );
        }
        status(
            403,
            "Forbidden",
            "configmaps is forbidden: ValidatingAdmissionPolicy 'x-epoch-floor-guard' with \
             binding 'x-epoch-floor-guard' denied request: the epoch-floor ConfigMap is changed by \
             the Hub's account only",
        )
    })
    .await;
    let h = hub(&api, Some(FLOOR_NAME));
    h.cluster.epoch_known(5_000);
    let made = h.client.create_pod(&pod("a"), false).await.unwrap_err();
    assert!(!matches!(create_error(made), ClusterError::Fenced(_)));
    let raise = h
        .client
        .raise_floor(FLOOR_NAME, 6_000, "1")
        .await
        .unwrap_err();
    assert!(!matches!(call_error(raise), ClusterError::Fenced(_)));
}

/// [6.4-J, C96 (3)] Taking a pod with its row is claiming it: the epoch of
/// the new holder replaces the old one, whatever it was.
#[tokio::test]
async fn adopting_a_pod_sets_the_epoch_of_the_hub_that_took_it() {
    let w = world(0);
    let api = Api::plain(model(w.clone())).await;
    let old = hub(&api, Some(FLOOR_NAME));
    let new = hub(&api, Some(FLOOR_NAME));
    old.cluster.epoch_known(5_000);
    new.cluster.epoch_known(9_000);
    let made = old.client.create_pod(&pod("a"), false).await.unwrap();
    let uid = made["metadata"]["uid"].as_str().unwrap().to_owned();
    new.cluster.claim("a", Some(&uid)).await.unwrap();
    assert_eq!(pod_epoch(&w.lock().unwrap().pods["a"]), Some(9_000));
    // A pod that is not there, or of another UID, is not claimed and is no
    // error; a cluster without the fence claims nothing.
    new.cluster.claim("gone", None).await.unwrap();
    new.cluster.claim("a", Some("another")).await.unwrap();
    let plain = hub(&api, None);
    plain.cluster.epoch_known(9_999);
    plain.cluster.claim("a", Some(&uid)).await.unwrap();
    assert_eq!(pod_epoch(&w.lock().unwrap().pods["a"]), Some(9_000));
}

/// [6.4-J, C96 (3)] The floor is read, raised only upward, and raised
/// again on a conflict; a Hub that finds it above its own epoch leaves it.
#[tokio::test]
async fn the_floor_is_only_raised_and_a_conflict_reads_it_again() {
    let w = world(7_000);
    let conflicts = Arc::new(Mutex::new(1u32));
    let c2 = Arc::clone(&conflicts);
    let w2 = w.clone();
    let api = Api::plain(move |asked, n| {
        if asked.method == "PATCH" && asked.path().ends_with(FLOOR_NAME) {
            let mut left = c2.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                // Another Hub raised it between the read and the patch.
                let mut w = w2.lock().unwrap();
                w.floor = w.floor.max(8_000);
                w.floor_version += 1;
            }
        }
        model(w2.clone())(asked, n)
    })
    .await;
    let h = hub(&api, Some(FLOOR_NAME));
    assert_eq!(h.cluster.floor().await.unwrap(), Some(7_000));
    assert_eq!(h.cluster.raise_floor(9_000).await.unwrap(), Some(9_000));
    assert_eq!(w.lock().unwrap().floor, 9_000);
    // Never lowered: a Hub below it leaves it and is told it.
    assert_eq!(h.cluster.raise_floor(8_500).await.unwrap(), Some(9_000));
    assert_eq!(w.lock().unwrap().floor, 9_000);
    // An entry without the fence has no floor.
    let plain = hub(&api, None);
    assert_eq!(plain.cluster.floor().await.unwrap(), None);
    assert_eq!(plain.cluster.raise_floor(1).await.unwrap(), None);
    assert!(!plain.cluster.fence_on() && h.cluster.fence_on());
}

/// [6.4-J, C96 (3)] A floor that is not a number, or a ConfigMap that is
/// not there, is not a floor of zero: the Hub is told it cannot read it.
#[tokio::test]
async fn an_unreadable_floor_is_an_error_not_zero() {
    let api = Api::plain(|asked, _| {
        if asked.path().ends_with(FLOOR_NAME) {
            return Reply::Json(
                200,
                json!({"kind": "ConfigMap", "metadata": {"resourceVersion": "1"},
                    "data": {"floor": "-3"}})
                .to_string(),
            );
        }
        status(404, "NotFound", "no")
    })
    .await;
    let h = hub(&api, Some(FLOOR_NAME));
    let err = h.cluster.floor().await.unwrap_err();
    assert!(
        err.to_string().contains("not a non-negative whole number"),
        "{err}"
    );
    let other = hub(&api, Some("another"));
    assert!(other.cluster.floor().await.is_err());
}
