//! The epoch floor in the remote kind's machine (stage 6, piece 6.4-J;
//! C96 (3)): which Hub raises it, what a joiner takes, and the
//! stand-down of a Hub that is behind it. A cluster of the test's own
//! answers the floor and the fence's refusals; no pod and no agent is
//! needed, so these run everywhere.

#[path = "support/kube.rs"]
mod kube;

use openseat_exec::backend::BoxFuture;
use openseat_exec::kubernetes::pod::PodKind;
use openseat_exec::remote::authority::{
    Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
};
use openseat_exec::remote::cluster::{Cluster, ClusterError, Pod, PodList, PodPlan};
use openseat_exec::remote::machine::{Remote, RemoteConfig};
use openseat_exec::remote::records::{MemRecords, OnlyMember};
use serde_json::Value;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Seen {
    floor: i64,
    known: Vec<i64>,
    raised: Vec<i64>,
    reads: u32,
    created: u32,
    deleted: u32,
    claimed: u32,
    /// What a create answers: the fence's refusal, when set.
    fenced: bool,
}

struct Fake {
    on: bool,
    seen: Arc<Mutex<Seen>>,
}

impl Cluster for Fake {
    fn create<'a>(
        &'a self,
        _plan: &'a PodPlan,
        _sent: &'a Value,
    ) -> BoxFuture<'a, Result<Pod, ClusterError>> {
        Box::pin(async move {
            let mut s = self.seen.lock().unwrap();
            s.created += 1;
            if s.fenced {
                return Err(ClusterError::Fenced(
                    "the pod's epoch is below the openseat epoch floor of x".to_owned(),
                ));
            }
            Err(ClusterError::Unavailable(
                "the fake makes no pod".to_owned(),
            ))
        })
    }
    fn get<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, Result<Option<Pod>, ClusterError>> {
        Box::pin(async { Ok(None) })
    }
    fn list<'a>(
        &'a self,
        _i: &'a str,
        _b: &'a str,
    ) -> BoxFuture<'a, Result<PodList, ClusterError>> {
        Box::pin(async {
            Ok(PodList {
                pods: Vec::new(),
                complete: true,
            })
        })
    }
    fn delete<'a>(
        &'a self,
        _name: &'a str,
        _uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>> {
        Box::pin(async move {
            let mut s = self.seen.lock().unwrap();
            s.deleted += 1;
            if s.fenced {
                return Err(ClusterError::Fenced(
                    "below the openseat epoch floor".to_owned(),
                ));
            }
            Ok(())
        })
    }
    fn epoch_known(&self, epoch: i64) {
        self.seen.lock().unwrap().known.push(epoch);
    }
    fn fence_on(&self) -> bool {
        self.on
    }
    fn floor(&self) -> BoxFuture<'_, Result<Option<i64>, ClusterError>> {
        Box::pin(async move {
            let mut s = self.seen.lock().unwrap();
            s.reads += 1;
            Ok(self.on.then_some(s.floor))
        })
    }
    fn raise_floor(&self, epoch: i64) -> BoxFuture<'_, Result<Option<i64>, ClusterError>> {
        Box::pin(async move {
            let mut s = self.seen.lock().unwrap();
            s.raised.push(epoch);
            s.floor = s.floor.max(epoch);
            Ok(self.on.then_some(s.floor))
        })
    }
    fn claim<'a>(
        &'a self,
        _name: &'a str,
        _uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>> {
        Box::pin(async move {
            self.seen.lock().unwrap().claimed += 1;
            Ok(())
        })
    }
}

fn remote(on: bool, alone: bool, floor: i64) -> (Remote, Arc<Mutex<Seen>>) {
    let seen = Arc::new(Mutex::new(Seen {
        floor,
        ..Seen::default()
    }));
    let mut cfg = RemoteConfig::new("k8s", "inst-1", "member-1", "hub-1");
    cfg.alone = alone;
    let key = AuthorityKey::generate("test authority").unwrap();
    let creds = HubCredentials::new(
        Authorities::new(AuthoritySet::single(key)),
        "member-1",
        "inst-1",
        DEFAULT_CERT_LIFE,
    );
    let remote = Remote::new(
        cfg,
        Arc::new(Fake {
            on,
            seen: Arc::clone(&seen),
        }),
        Arc::new(MemRecords::new()),
        Arc::new(OnlyMember),
        creds,
        |_| std::path::PathBuf::from("/nonexistent"),
    );
    (remote, seen)
}

/// Far above any epoch another test of this process takes (the last epoch
/// is process-wide), so the one that must be below the floor is.
const FAR_AHEAD: i64 = 100 * 86_400_000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// [6.4-J, C96 (3)] A Hub that started alone in its copy of the state
/// raises the floor to its own epoch, once, and tells the cluster the
/// epoch so that every pod it makes carries it.
#[tokio::test]
async fn a_hub_that_started_alone_raises_the_floor_to_its_epoch() {
    let (remote, seen) = remote(true, true, 1_000);
    let epoch = remote.epoch().await.unwrap();
    assert!(epoch >= now_ms() - 60_000, "{epoch}");
    assert_eq!(remote.epoch().await.unwrap(), epoch, "computed once");
    let s = seen.lock().unwrap();
    assert_eq!(s.known, [epoch]);
    assert_eq!(s.raised, [epoch]);
    assert_eq!(s.reads, 1);
    assert_eq!(remote.stood_down(), None);
}

/// [6.4-J, C96 (3)] A member that joins others takes at least the floor
/// whatever its own clock says, and raises nothing: the floor is the epoch
/// of the Hub that began the copy's generation.
#[tokio::test]
async fn a_member_that_joins_takes_at_least_the_floor_and_raises_nothing() {
    let ahead = now_ms() + 3_600_000;
    let (remote, seen) = remote(true, false, ahead);
    let epoch = remote.epoch().await.unwrap();
    assert!(epoch >= ahead, "{epoch} against the floor {ahead}");
    let s = seen.lock().unwrap();
    assert!(s.raised.is_empty());
    assert_eq!(remote.stood_down(), None);
}

/// [6.4-J, C96 (3)] A Hub that started alone and finds the floor above
/// the epoch it can take (another Hub started since, or its host's clock
/// is behind) stands down at once: it makes no pod and deletes none, and
/// says why.
#[tokio::test]
async fn a_hub_that_finds_itself_below_the_floor_stands_down_at_once() {
    let (remote, seen) = remote(true, true, now_ms() + FAR_AHEAD);
    remote.epoch().await.unwrap();
    let why = remote.stood_down().expect("stood down");
    assert!(why.contains("below the floor"), "{why}");
    assert!(why.contains("behind"), "{why}");
    assert!(seen.lock().unwrap().raised.is_empty(), "it raised nothing");
    let cluster = remote.cluster();
    let plan = kube::plan(PodKind::Service);
    let made = cluster.create(&plan, &Value::Null).await.unwrap_err();
    assert!(
        matches!(made, ClusterError::Unavailable(m) if m.contains("below the epoch floor") || m.contains("below the floor"))
    );
    cluster.delete("p", None).await.unwrap_err();
    let s = seen.lock().unwrap();
    assert_eq!((s.created, s.deleted), (0, 0), "the cluster was not asked");
}

/// [6.4-J, C96 (3)] The API's refusal of an epoch below the floor is the
/// stand-down too: the first refused create stops every later create and
/// delete before they reach the cluster, and `admin status` has the text.
#[tokio::test]
async fn a_refusal_by_the_fence_stands_the_hub_down() {
    let (remote, seen) = remote(true, true, 0);
    remote.epoch().await.unwrap();
    assert_eq!(remote.stood_down(), None);
    seen.lock().unwrap().fenced = true;
    let cluster = remote.cluster();
    let plan = kube::plan(PodKind::Service);
    let first = cluster.create(&plan, &Value::Null).await.unwrap_err();
    assert!(
        matches!(first, ClusterError::Unavailable(ref m) if m.contains("refused this Hub")),
        "{first:?}"
    );
    assert!(remote.stood_down().unwrap().contains("restart this one"));
    let again = cluster.delete("p", Some("u")).await.unwrap_err();
    assert!(matches!(again, ClusterError::Unavailable(_)));
    assert!(cluster.claim("p", None).await.is_err());
    assert!(cluster.raise_floor(1).await.is_err());
    let s = seen.lock().unwrap();
    assert_eq!((s.created, s.deleted, s.claimed), (1, 0, 0));
}

/// [6.4-J, C96 (3)] A command or `check` holds no lock: it joins (an epoch
/// of at least the floor) and never raises it.
#[tokio::test]
async fn a_process_that_holds_no_lock_never_raises_the_floor() {
    let (remote, seen) = remote(true, false, 5_000);
    remote.epoch().await.unwrap();
    assert!(seen.lock().unwrap().raised.is_empty());
}

/// [6.4-J, C96 (3)] Without the fence on the entry the floor is not read,
/// nothing is raised, and the machine behaves as before.
#[tokio::test]
async fn an_entry_without_the_fence_reads_and_raises_nothing() {
    let (remote, seen) = remote(false, true, 0);
    remote.epoch().await.unwrap();
    let s = seen.lock().unwrap();
    assert_eq!((s.reads, s.raised.len()), (0, 0));
    assert_eq!(s.known.len(), 1, "the epoch is still told");
    assert_eq!(remote.stood_down(), None);
}

// ----- what `check` says of the fence ---------------------------------------

mod judged {
    use openseat_exec::backend::{ReportLevel, ReportSection};
    use openseat_exec::kubernetes::check::judge_fence;
    use openseat_exec::kubernetes::protect::{DryRun, FenceSeen};
    use serde_json::json;

    const NOW: i64 = 1_800_000_000_000;

    fn refused(by_policy: bool) -> DryRun {
        if by_policy {
            by(openseat_exec::kubernetes::fence::FLOOR_MARK)
        } else {
            DryRun::Refused(
                "pods \"p\" is forbidden: ValidatingAdmissionPolicy 'x-content' with binding \
                 'x-content' denied request: another rule"
                    .to_owned(),
            )
        }
    }

    /// The API's report of a denial by the fence's policy, with its words.
    fn by(words: &str) -> DryRun {
        DryRun::Refused(format!(
            "pods \"p\" is forbidden: ValidatingAdmissionPolicy 'x-epoch-fence' with binding \
             'x-epoch-fence' denied request: the pod {words} of x"
        ))
    }

    fn admitted() -> DryRun {
        DryRun::Admitted(json!({}))
    }

    fn sound() -> FenceSeen {
        FenceSeen {
            config_map: "openseat-epoch-floor".to_owned(),
            floor: Ok(NOW - 5_000),
            epoch: None,
            below: Some(refused(true)),
            missing: Some(by(openseat_exec::kubernetes::fence::NO_EPOCH_MARK)),
            own: Some(admitted()),
            objects: vec![("policy `openseat-epoch-fence`".to_owned(), Ok(()))],
        }
    }

    fn judged(seen: &FenceSeen) -> Vec<(ReportLevel, String)> {
        let mut s = ReportSection::new("fence");
        judge_fence(&mut s, seen, NOW);
        s.lines.into_iter().map(|l| (l.level, l.text)).collect()
    }

    fn problems(lines: &[(ReportLevel, String)]) -> Vec<&str> {
        lines
            .iter()
            .filter(|(level, _)| *level == ReportLevel::Problem)
            .map(|(_, text)| text.as_str())
            .collect()
    }

    /// [6.4-J, C96 (3)] A sound fence is no problem, and says the floor, the
    /// epoch a Hub started now would take, and what it cannot see.
    #[test]
    fn a_sound_fence_is_shown_with_its_floor_and_what_is_not_verified() {
        let lines = judged(&sound());
        assert!(problems(&lines).is_empty(), "{lines:?}");
        let text: String = lines
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains(&format!("epoch floor is {}", NOW - 5_000)),
            "{text}"
        );
        assert!(
            text.contains("a Hub started now takes an epoch of at least"),
            "{text}"
        );
        assert!(
            text.contains("refused by the policy, as it must be"),
            "{text}"
        );
        assert!(
            text.contains("the policy `openseat-epoch-fence` is there"),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|(level, t)| *level == ReportLevel::NotProbed
                    && t.contains("no other Hub of this installation runs")),
            "{text}"
        );
    }

    /// [6.4-J, C96 (3)] A policy that is not there, not bound or not
    /// matching the account admits a pod below the floor: a problem.
    #[test]
    fn a_pod_below_the_floor_that_is_admitted_is_a_problem() {
        let mut seen = sound();
        seen.below = Some(admitted());
        let lines = judged(&seen);
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(found[0].contains("was admitted"), "{found:?}");
        assert!(
            found[0].contains("is not refused by the cluster"),
            "{found:?}"
        );
        let mut seen = sound();
        seen.missing = Some(admitted());
        assert!(problems(&judged(&seen))[0].contains("a pod with no epoch was admitted"));
    }

    /// [6.4-J, C96 (3)] A refusal that is not the fence's own words proves
    /// nothing of the fence.
    #[test]
    fn a_refusal_by_another_rule_is_not_the_fence() {
        let mut seen = sound();
        seen.below = Some(refused(false));
        let lines = judged(&seen);
        assert!(
            problems(&lines)[0].contains("not by the epoch fence"),
            "{lines:?}"
        );
    }

    /// [6.4-J, C96 (3)] An unreadable floor, a floor above the clock, an
    /// epoch below the floor, and a dry run that was not answered, each by
    /// name.
    #[test]
    fn the_floor_the_clock_and_the_unanswered_are_each_named() {
        let mut seen = sound();
        seen.floor = Err("no right".to_owned());
        seen.below = None;
        seen.missing = None;
        seen.own = None;
        let lines = judged(&seen);
        assert!(
            problems(&lines)[0].contains("cannot be read from the ConfigMap"),
            "{lines:?}"
        );
        let mut seen = sound();
        seen.floor = Ok(NOW + 60_000);
        let lines = judged(&seen);
        assert!(
            problems(&lines)
                .iter()
                .any(|p| p.contains("above this host's clock")),
            "{lines:?}"
        );
        let mut seen = sound();
        seen.epoch = Some(NOW - 1_000_000);
        assert!(
            problems(&judged(&seen))[0].contains("below the floor"),
            "{:?}",
            judged(&seen)
        );
        let mut seen = sound();
        seen.own = Some(refused(false));
        assert!(problems(&judged(&seen))[0].contains("A Hub started here would not make pods"));
        let mut seen = sound();
        seen.own = Some(DryRun::Unknown("timed out".to_owned()));
        assert!(problems(&judged(&seen))[0].contains("was not answered"));
    }

    /// [6.4-J, C96 (3)] At floor 0 no pod is below it, and says so; the
    /// policies the Hub may not read are not a problem, and ones that are
    /// not there are.
    #[test]
    fn a_floor_of_zero_and_the_objects_the_hub_may_not_read() {
        let mut seen = sound();
        seen.floor = Ok(0);
        seen.below = None;
        seen.objects = vec![
            ("policy `p`".to_owned(), Err("403 forbidden".to_owned())),
            ("binding `b`".to_owned(), Err("404 not found".to_owned())),
        ];
        let lines = judged(&seen);
        assert!(
            lines
                .iter()
                .any(|(level, t)| *level == ReportLevel::NotProbed
                    && t.contains("the floor is 0 or unread")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|(level, t)| *level == ReportLevel::NotProbed && t.contains("may not read it")));
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(found[0].contains("binding `b` cannot be read"));
        // A custom ConfigMap name hides the policies' names.
        let mut seen = sound();
        seen.objects.clear();
        assert!(
            judged(&seen)
                .iter()
                .any(|(_, t)| t.contains("the policies by name"))
        );
    }
}
