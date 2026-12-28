//! The volumes of a galaxy over the API (GX3; design `galaxies.md`, part A §5
//! and §7): who makes, counts, mounts and deletes them, what each refusal is
//! called, and what nobody learns.

mod common;
#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use galaxy_world::{ANALYTICS, Answer, Hub, MINUTE, world_on, world_with};
use openseat_exec::VolumeSupport;
use openseat_exec::fake::FakeBackend;
use openseat_store::model::{
    HostMark, JoinRule, NewMember, NodeId, Principal as Member, Release, Space,
};
use openseat_store::repo::{BackendRepo, GalaxyRepo, MemberRepo, SpaceRepo, VolumeRepo};
use openseat_types::{Error, ErrorCode};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const VOLUMES: &str = "/api/v1/galaxies/analytics/volumes";
const SHARED: &str = "/api/v1/galaxies/analytics/volumes/shared";
const MIB: u64 = 1024 * 1024;

/// Quotas that are only counted, which is all the backend of these tests
/// has, and room for the volumes of the galaxies.
const MEASURED: &str = "[storage]\nmeasured_quotas = true\n\
    [galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n";

/// The two spaces of `analytics`, on the backend of the tests, and the volume
/// `shared` in no space.
async fn world() -> Hub {
    let hub = world_with(MEASURED).await;
    for name in ["ingest", "board"] {
        placed_space(&hub, name).await;
    }
    volume(&hub, "shared").await;
    hub
}

async fn space(hub: &Hub, name: &str) -> Space {
    let found = hub.app.store.space_by_name(name).await.unwrap();
    found.expect("the space")
}

/// A space of the galaxy that `gpub` made, as after its first deployment.
async fn placed_space(hub: &Hub, name: &str) {
    let made = hub
        .post(
            "gpub",
            &format!("{ANALYTICS}/spaces"),
            json!({"name": name, "type": "fastapi"}),
        )
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = space(hub, name).await.id;
    let on = hub.app.store.record_space_backend(id, "testing").await;
    assert_eq!(on.unwrap(), "testing");
}

fn body_of(name: &str) -> Value {
    json!({"name": name, "kind": "process", "quota": 50 * MIB})
}

async fn volume(hub: &Hub, name: &str) -> Value {
    let made = hub.post("gown", VOLUMES, body_of(name)).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    made.json()
}

fn mount_path(volume: &str, space: &str) -> String {
    format!("{VOLUMES}/{volume}/mounts/{space}")
}

async fn mount(hub: &Hub, who: &str, volume: &str, space: &str, read_only: bool) -> Answer {
    let body = json!({"path": format!("/mnt/{volume}"), "read_only": read_only});
    let path = mount_path(volume, space);
    hub.send(hub.token(who), "PUT", &path, None, Some(body))
        .await
}

async fn unmount(hub: &Hub, who: &str, volume: &str, space: &str) -> Answer {
    let path = mount_path(volume, space);
    hub.send(hub.token(who), "DELETE", &path, None, None).await
}

/// Where the backend of the tests keeps the volume.
async fn tree(hub: &Hub, name: &str) -> PathBuf {
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    let galaxy = galaxy.unwrap().id;
    let volume = hub.app.store.volume_by_name(galaxy, name).await.unwrap();
    hub.app.layout.process_volume(volume.unwrap().id)
}

/// The nine requests: the eight routes, and the volume that is counted now.
/// Those that change are refused after the check of who asks: at a revision
/// that nothing has, under a name that is taken, for a volume that is not
/// deleted, at a path that is no volume's, for a mount that is not there.
fn nine() -> [(&'static str, String, Option<i64>, Option<Value>); 9] {
    let at = mount_path("shared", "board");
    let quota = json!({"quota": 60 * MIB});
    [
        ("GET", VOLUMES.into(), None, None),
        ("GET", SHARED.into(), None, None),
        ("GET", format!("{SHARED}?measure=true"), None, None),
        ("POST", VOLUMES.into(), None, Some(body_of("shared"))),
        ("PATCH", SHARED.into(), Some(999), Some(quota)),
        ("DELETE", SHARED.into(), Some(999), None),
        ("POST", format!("{SHARED}/restore"), None, Some(json!({}))),
        (
            "PUT",
            at.clone(),
            None,
            Some(json!({"path": "/etc", "read_only": true})),
        ),
        ("DELETE", at, None, None),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_of_volumes_by_every_account() {
    let hub = world().await;
    const OK: (u16, Option<&str>) = (200, None);
    const NO: (u16, Option<&str>) = (403, Some("auth.forbidden"));
    const NONE: (u16, Option<&str>) = (404, Some("galaxy.not_found"));
    const STALE: (u16, Option<&str>) = (409, Some("conflict.revision"));
    const TAKEN: (u16, Option<&str>) = (409, Some("conflict.name_taken"));
    const PATH: (u16, Option<&str>) = (400, Some("volume.path_invalid"));
    const NO_MOUNT: (u16, Option<&str>) = (404, Some("volume.not_found"));
    let manages = |restore| [OK, OK, OK, TAKEN, STALE, STALE, restore, PATH, NO_MOUNT];
    let sees = [OK, OK, NO, NO, NO, NO, NO, NO, NO];
    // The restore needs a server's permission, which is asked first.
    let hidden = [NONE, NONE, NONE, NONE, NONE, NONE, NO, NONE, NONE];
    let table = [
        ("adm", manages(STALE)),
        ("mgr", hidden),
        ("gown", manages(NO)),
        ("gadm", manages(NO)),
        ("gpub", sees),
        ("gmem", sees),
        ("pub-plain", hidden),
        ("vwr", sees),
    ];
    for (who, want) in table {
        for ((method, path, revision, body), want) in nine().into_iter().zip(want) {
            let token = hub.token(who);
            let ask = |path: String| {
                let body = body.clone();
                let hub = &hub;
                async move { hub.send(token, method, &path, revision, body).await }
            };
            let answer = ask(path.clone()).await;
            let said = String::from_utf8_lossy(&answer.body).into_owned();
            assert_eq!(answer.outcome(), want, "{who}: {method} {path}: {said}");
            // A volume that is not there, and a text that is no volume's
            // name, are told apart by nobody who may not see the galaxy.
            if answer.code.as_deref() == Some("galaxy.not_found") {
                for (from, to) in [
                    ("shared", "nosuch"),
                    ("shared", "No_Such"),
                    ("analytics", "nosuch"),
                    ("analytics", "No_Such"),
                ] {
                    let other = path.replace(from, to);
                    let missing = ask(other.clone()).await;
                    assert_eq!(missing.outcome(), answer.outcome(), "{who}: {other}");
                    assert_eq!(missing.message(), answer.message(), "{who}: {other}");
                }
            }
        }
    }
    // Whoever may ask is told so of a volume that is not there; a name that
    // is no name has the same answer.
    for (method, path, revision, body) in nine() {
        if !path.contains("shared") {
            continue;
        }
        let body = body.map(|b| match path.contains("mounts") {
            true => json!({"path": "/mnt/x", "read_only": true}),
            false => b,
        });
        for name in ["nosuch", "No_Such"] {
            let path = path.replace("shared", name);
            let answer = hub
                .send(hub.token("adm"), method, &path, revision, body.clone())
                .await;
            assert_eq!(answer.outcome(), NO_MOUNT, "{method} {path}");
        }
    }
    // Nothing was changed.
    let shown = hub.get("gmem", SHARED).await.json();
    assert_eq!(shown["revision"], 2, "{shown}");
    assert_eq!(shown["mounts"], json!([]));
}

/// A volume from its creation to its end: what each answer holds, and what
/// is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_is_made_mounted_deleted_and_restored() {
    let hub = world().await;
    let shown = hub.get("gmem", SHARED).await.json();
    assert_eq!(shown["name"], "shared");
    assert_eq!(shown["kind"], "process");
    assert_eq!(shown["method"], "measured");
    assert_eq!(shown["state"], "ready");
    assert_eq!(shown["quota"], 50 * MIB);
    for absent in ["delete_after", "warnings"] {
        assert!(shown.get(absent).is_none(), "{shown}");
    }
    // What it holds is counted when it is asked.
    let file = tree(&hub, "shared").await.join("a file");
    std::fs::write(file, vec![1_u8; 100_000]).unwrap();
    let measured = hub.get("gadm", &format!("{SHARED}?measure=true")).await;
    assert_eq!(measured.outcome(), (200, None), "{}", measured.json());
    let measured = measured.json();
    assert!(measured["used"].as_u64().unwrap() >= 100_000, "{measured}");
    assert!(measured["measured_at"].is_string(), "{measured}");
    let unknown = hub.get("gadm", &format!("{SHARED}?measured=true")).await;
    assert_eq!(unknown.outcome(), (400, Some("request.invalid")));

    // No instance runs, so the answer to a mount is the volume, with what to
    // beware of.
    let mounted = mount(&hub, "gown", "shared", "ingest", false).await;
    assert_eq!(mounted.outcome(), (200, None), "{}", mounted.json());
    let mounted = mount(&hub, "gown", "shared", "board", true).await;
    assert_eq!(mounted.outcome(), (200, None), "{}", mounted.json());
    let mounted = mounted.json();
    let warned = mounted["warnings"][0].as_str().unwrap();
    assert!(warned.contains("read-only"), "{mounted}");
    let mounts = json!([
        {"space": "board", "path": "/mnt/shared", "read_only": true},
        {"space": "ingest", "path": "/mnt/shared", "read_only": false},
    ]);
    assert_eq!(mounted["mounts"], mounts);
    let listed = hub.get("vwr", VOLUMES).await.json();
    assert_eq!(listed[0]["mounts"], mounts, "{listed}");
    assert!(listed[0].get("warnings").is_none(), "{listed}");
    // The space lists the mount for who reads its settings, and says to the
    // others that it does not tell.
    let of_space = json!([{"volume": "shared", "path": "/mnt/shared", "read_only": true}]);
    let board = hub.get("gpub", "/api/v1/spaces/board").await.json();
    assert_eq!(board["mounts"], of_space, "{board}");
    let board = hub.get("gmem", "/api/v1/spaces/board").await.json();
    assert!(board.get("mounts").is_none(), "{board}");

    let revision = listed[0]["revision"].as_i64().unwrap();
    let wide = json!({"quota": 70 * MIB, "shared_writers": true});
    let changed = hub.change("gown", "PATCH", SHARED, revision, Some(wide));
    let changed = changed.await;
    assert_eq!(changed.outcome(), (200, None), "{}", changed.json());
    let changed = changed.json();
    assert_eq!(changed["quota"], 70 * MIB);
    assert_eq!(changed["shared_writers"], true);
    let warned = changed["warnings"][0].as_str().unwrap();
    assert!(warned.contains("SQLite"), "{changed}");
    let revision = changed["revision"].as_i64().unwrap();
    let nothing = hub.change("gown", "PATCH", SHARED, revision, Some(json!({})));
    assert_eq!(nothing.await.outcome(), (400, Some("request.invalid")));
    let absent = hub
        .send(hub.token("gown"), "DELETE", SHARED, None, None)
        .await;
    assert_eq!(absent.outcome(), (400, Some("request.invalid")));

    for space in ["ingest", "board"] {
        let ended = unmount(&hub, "gown", "shared", space).await;
        assert_eq!(ended.outcome(), (200, None), "{}", ended.json());
    }
    let before = hub.app.now();
    let deleted = hub.change("gown", "DELETE", SHARED, revision, None).await;
    assert_eq!(deleted.outcome(), (200, None), "{}", deleted.json());
    let deleted = deleted.json();
    assert_eq!(deleted["state"], "deleting");
    let until: openseat_types::api::Timestamp =
        deleted["delete_after"].as_str().unwrap().parse().unwrap();
    let held = until.as_millis() - before;
    assert!((24 * 60 * MINUTE..24 * 60 * MINUTE + 10 * MINUTE).contains(&held));
    // It is listed while it can be restored, and restored by who manages the
    // galaxies of the server.
    let listed = hub.get("gmem", VOLUMES).await.json();
    assert_eq!(listed[0]["delete_after"], deleted["delete_after"]);
    let restore = format!("{SHARED}/restore");
    let refused = hub.post("gown", &restore, json!({})).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    assert!(refused.message().contains("`server.galaxies.manage`"));
    let restored = hub.post("adm", &restore, json!({})).await;
    assert_eq!(restored.outcome(), (200, None), "{}", restored.json());
    let restored = restored.json();
    assert_eq!(restored["state"], "ready");
    assert!(restored.get("delete_after").is_none(), "{restored}");

    // The events tell who, and from where.
    hub.app.events.flush().await;
    let events = hub.get("gown", &format!("{ANALYTICS}/events")).await.json();
    let events = events["items"].as_array().unwrap();
    for (kind, by) in [
        ("volume.created", "gown"),
        ("volume.mounted", "gown"),
        ("volume.resized", "gown"),
        ("volume.unmounted", "gown"),
        ("volume.deleted", "gown"),
        ("volume.restored", "adm"),
    ] {
        let event = events.iter().find(|e| e["kind"] == kind);
        let event = event.unwrap_or_else(|| panic!("no {kind}: {events:?}"));
        assert_eq!(event["actor"], by, "{event}");
    }
}

/// The two permissions of a mount: each alone is refused, and names the
/// other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_needs_both_permissions() {
    let mut hub = world().await;
    let role = |name: &str, space_role: Value| {
        json!({
            "kind": "galaxy", "name": name, "space_role": space_role,
            "permissions": ["galaxy.open", "galaxy.volumes.manage"],
        })
    };
    for role in [role("keeper", json!("viewer")), role("blind", Value::Null)] {
        let made = hub.post("adm", "/api/v1/roles", role).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
    }
    for (name, role) in [("keeper", "keeper"), ("blind", "blind")] {
        let id = hub.account(name, "publisher").await;
        hub.join("analytics", Member::User(id), role).await;
    }
    let both = async |who: &str, space: &str| {
        [
            mount(&hub, who, "shared", space, true).await,
            unmount(&hub, who, "shared", space).await,
        ]
    };
    for (who, missing) in [
        ("keeper", "`space.settings.edit`"),
        ("gpub", "`galaxy.volumes.manage`"),
    ] {
        for refused in both(who, "board").await {
            let said = refused.message();
            assert_eq!(refused.outcome(), (403, Some("auth.forbidden")), "{said}");
            assert!(said.contains(missing), "{who}: {said}");
        }
    }
    // Of a space that they may not open, that is another's, or that is not
    // there, all are told the same.
    let personal = json!({"name": "sales", "type": "fastapi"});
    let made = hub.post("pub-plain", "/api/v1/spaces", personal).await;
    assert_eq!(made.outcome(), (201, None));
    for (who, spaces) in [
        ("blind", &["board", "sales", "nosuch", "No_Such"][..]),
        ("gown", &["sales", "nosuch", "No_Such"]),
        ("adm", &["sales", "nosuch"]),
    ] {
        for space in spaces {
            for refused in both(who, space).await {
                let want = (404, Some("galaxy.space_not_in"));
                assert_eq!(refused.outcome(), want, "{who}: {space}");
                let first = both(who, "nosuch").await;
                assert_eq!(refused.message(), first[0].message(), "{who}: {space}");
            }
        }
    }
    let shown = hub.get("gown", SHARED).await.json();
    assert_eq!(shown["mounts"], json!([]));
    for done in both("gadm", "board").await {
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    }
}

/// Whoever sees the galaxy sees the names of the spaces that mount its
/// volumes, also of one they may not open: `galaxy.open` gives the volumes
/// and their mounts (design, §3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mounts_are_shown_with_the_galaxy() {
    let mut hub = world().await;
    let role = json!({"kind": "galaxy", "name": "blind", "permissions": ["galaxy.open"]});
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = hub.account("blind", "publisher").await;
    hub.join("analytics", Member::User(id), "blind").await;
    let mounted = mount(&hub, "gown", "shared", "ingest", false).await;
    assert_eq!(mounted.outcome(), (200, None));
    let missing = hub.get("blind", "/api/v1/spaces/ingest").await;
    assert_eq!(missing.outcome(), (404, Some("request.not_found")));
    let shown = hub.get("blind", SHARED).await.json();
    assert_eq!(shown["mounts"][0]["space"], "ingest", "{shown}");
}

fn has(answer: &Answer, code: &str, says: &[&str]) {
    let said = answer.message();
    assert_eq!(answer.code.as_deref(), Some(code), "{said}");
    for part in says {
        assert!(said.contains(part), "{code}: `{part}` is not in: {said}");
    }
}

/// The ten refusals of volumes over the API, each with its status and with
/// what to change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_refusal_has_its_code() {
    let hub = world().await;
    let missing = hub.get("gown", &format!("{VOLUMES}/nosuch")).await;
    has(&missing, "volume.not_found", &["volume list"]);
    assert_eq!(missing.status, 404);

    let relative = hub
        .send(
            hub.token("gown"),
            "PUT",
            &mount_path("shared", "board"),
            None,
            Some(json!({"path": "/srv/data", "read_only": true})),
        )
        .await;
    has(&relative, "volume.path_invalid", &["/mnt"]);
    assert_eq!(relative.status, 400);

    // A space that was never deployed has no backend yet.
    let made = hub
        .post(
            "gpub",
            &format!("{ANALYTICS}/spaces"),
            json!({"name": "new", "type": "fastapi"}),
        )
        .await;
    assert_eq!(made.outcome(), (201, None));
    let refused = mount(&hub, "gown", "shared", "new", true).await;
    has(&refused, "volume.backend_mismatch", &["deploy"]);
    assert_eq!(refused.status, 409);

    let first = mount(&hub, "gown", "shared", "ingest", false).await;
    assert_eq!(first.outcome(), (200, None), "{}", first.json());
    let second = mount(&hub, "gown", "shared", "board", false).await;
    has(&second, "volume.writer_taken", &["ingest", "read-only"]);
    assert_eq!(second.status, 409);
    let shown = hub.get("gown", SHARED).await.json();
    let revision = shown["revision"].as_i64().unwrap();
    let used = hub.change("gown", "DELETE", SHARED, revision, None).await;
    has(&used, "volume.in_use", &["ingest"]);
    assert_eq!(used.status, 409);
    assert_eq!(used.json()["detail"]["spaces"], json!(["ingest"]));

    let other = json!({"name": "units", "kind": "systemd", "quota": MIB});
    let refused = hub.post("gown", VOLUMES, other).await;
    has(&refused, "volume.unsupported", &["no backend", "`systemd`"]);
    assert_eq!(refused.status, 409);

    // Over the quota: only the one who writes already goes on.
    let small = json!({"name": "small", "kind": "process", "quota": 4096});
    let made = hub.post("gown", VOLUMES, small).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let file = tree(&hub, "small").await.join("large");
    std::fs::write(file, vec![1_u8; 100_000]).unwrap();
    let path = format!("{VOLUMES}/small");
    let counted = hub.get("gown", &format!("{path}?measure=true")).await;
    let counted = counted.json();
    assert_eq!(counted["state"], "over_quota", "{counted}");
    let refused = mount(&hub, "gown", "small", "board", false).await;
    has(&refused, "volume.over_quota", &["quota"]);
    assert_eq!(refused.status, 409);
    let revision = counted["revision"].as_i64().unwrap();
    let lower = json!({"quota": 1024});
    let refused = hub.change("gown", "PATCH", &path, revision, Some(lower));
    has(&refused.await, "volume.over_quota", &["quota"]);

    // Eight volumes in one space.
    let mut names = vec!["shared".to_owned()];
    for n in 1..=8 {
        let name = format!("more-{n}");
        volume(&hub, &name).await;
        names.push(name);
        if names.len() < 9 {
            let name = &names[names.len() - 1];
            let done = mount(&hub, "gown", name, "board", true).await;
            assert_eq!(done.outcome(), (200, None), "{}", done.json());
        }
    }
    let done = mount(&hub, "gown", "shared", "board", true).await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    let refused = mount(&hub, "gown", &names[8], "board", true).await;
    has(&refused, "volume.too_many", &["8"]);
    assert_eq!(refused.status, 400);
    // The bound of the galaxy: ten volumes.
    let refused = hub.post("gown", VOLUMES, body_of("eleventh")).await;
    has(&refused, "galaxy.at_limit", &[]);

    // More than the file system holds.
    let bounds = format!("{ANALYTICS}/bounds");
    let galaxy = hub.get("adm", ANALYTICS).await.json();
    let revision = galaxy["revision"].as_i64().unwrap();
    let wide = json!({"max_volumes": 100, "volume_quota": 1_u64 << 60});
    let set = hub.change("adm", "PUT", &bounds, revision, Some(wide));
    let set = set.await;
    assert_eq!(set.outcome(), (200, None), "{}", set.json());
    let huge = json!({"name": "huge", "kind": "process", "quota": 1_u64 << 59});
    let refused = hub.post("gown", VOLUMES, huge).await;
    has(&refused, "volume.no_room", &[]);
    assert_eq!(refused.status, 409);
}

/// Without the switch, a backend that only counts makes no volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_that_cannot_be_kept_is_refused_with_the_switch() {
    let hub = world_with("[galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n").await;
    let refused = hub.post("gown", VOLUMES, body_of("shared")).await;
    has(
        &refused,
        "volume.quota_unavailable",
        &["storage.measured_quotas"],
    );
    assert_eq!(refused.status, 409);
    assert_eq!(hub.get("gown", VOLUMES).await.json(), json!([]));
    // And without storage given to the galaxy, none either.
    let hub = world_with("[storage]\nmeasured_quotas = true\n").await;
    let refused = hub.post("gown", VOLUMES, body_of("shared")).await;
    has(&refused, "galaxy.at_limit", &[]);
}

/// A node of a release without galaxies would run a space without its
/// volumes: nothing is made or mounted while one is alive, and what is there
/// can still be taken away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mixed_cluster_makes_no_volume() {
    let hub = world().await;
    let mounted = mount(&hub, "gown", "shared", "ingest", true).await;
    assert_eq!(mounted.outcome(), (200, None));
    let node = NewMember {
        id: NodeId("old-node-id".to_owned()),
        name: "old-node".to_owned(),
        release: Release {
            text: "test".to_owned(),
            serial: 1,
        },
        platform: "test".to_owned(),
        fingerprints: std::collections::BTreeMap::new(),
        host: HostMark {
            boot_id: "test".to_owned(),
            lock_dev: 0,
            lock_ino: 0,
            pid: std::process::id(),
            process_started: 0,
        },
        proof: "test".to_owned(),
    };
    let rule = JoinRule {
        node_timeout: Duration::from_secs(30),
        succeeds: None,
    };
    hub.app.store.join_member(&node, &rule).await.unwrap();
    for who in ["gown", "adm"] {
        for refused in [
            hub.post(who, VOLUMES, body_of("new")).await,
            mount(&hub, who, "shared", "board", true).await,
        ] {
            let want = (409, Some("galaxy.cluster_mixed"));
            assert_eq!(refused.outcome(), want, "{who}");
        }
    }
    let ended = unmount(&hub, "gown", "shared", "ingest").await;
    assert_eq!(ended.outcome(), (200, None), "{}", ended.json());
}

/// A count can take minutes: two at once and no more, and what holds the
/// places holds back nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn few_volumes_are_counted_at_once() {
    let hub = world().await;
    let places = hub.app.measures.available_permits();
    assert_eq!(places, 2);
    let taken = hub.app.measures.try_acquire_many(2).unwrap();
    let path = format!("{SHARED}?measure=true");
    let refused = hub.get("gown", &path).await;
    has(&refused, "deploy.in_progress", &["Try again"]);
    assert_eq!(refused.status, 409);
    for path in [SHARED, VOLUMES] {
        assert_eq!(hub.get("gown", path).await.outcome(), (200, None));
    }
    drop(taken);
    let counted = hub.get("gown", &path).await;
    assert_eq!(counted.outcome(), (200, None), "{}", counted.json());
    // Each place is given back.
    assert_eq!(hub.app.measures.available_permits(), places);
}

/// The dashboard reads the volumes, and changes nothing but by a review; a
/// count is a change of the galaxy's storage for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dashboard_token_reads_the_volumes_and_changes_nothing() {
    let hub = world().await;
    let token = hub.dashboard("gown", MINUTE).await;
    for (method, path, revision, body) in nine() {
        let answer = hub.send(&token, method, &path, revision, body).await;
        let want = match (method, path.contains("measure")) {
            ("GET", false) => (200, None),
            ("GET", true) => (403, Some("auth.forbidden")),
            _ => (403, Some("auth.review_required")),
        };
        assert_eq!(answer.outcome(), want, "{method} {path}");
    }
}

/// What a backend says of the host's directories is for administrators.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_administrator_is_told_a_path_of_the_host() {
    const HOST: &str = "/data/volumes";
    let fake = FakeBackend::new();
    let hub = Hub::start_on(MEASURED, Arc::new(fake.clone())).await;
    let hub = world_on(hub).await;
    volume(&hub, "shared").await;
    let failure = Error::new(
        ErrorCode::VolumeQuotaUnavailable,
        format!("`{HOST}` cannot be read"),
    );
    fake.set_volume_error("measure_volume", Some(failure));
    let count = format!("{SHARED}?measure=true");
    let ask = async |who: &str| {
        let counted = hub.get(who, &count).await;
        let made = hub.post(who, VOLUMES, body_of("second")).await;
        [counted, made]
    };
    fake.set_volume_support(VolumeSupport {
        volumes: false,
        reason: Some(format!("`{HOST}` is on no file system for volumes")),
        ..VolumeSupport::default()
    });
    let (told, owner) = (ask("adm").await, ask("gown").await);
    for (told, owner) in told.iter().zip(&owner) {
        assert!(!told.status.is_success());
        assert!(told.message().contains(HOST), "{}", told.message());
        assert_eq!(owner.outcome(), told.outcome());
        let message = owner.message();
        assert!(!message.contains(HOST), "{message}");
        assert!(message.contains("Ask an administrator"), "{message}");
    }
}

/// `admin status` says how each backend keeps quotas, and `check` reads the
/// volumes of the database. A look at a backend that does not answer costs
/// its part and not the answer. An installation without volumes sees none of
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_and_the_check_say_how_volumes_are_kept() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::{Probe, Role};
    const STATUS: &str = "/api/v1/admin/status";
    let plain = world_with("").await;
    let status = plain.get("adm", STATUS).await.json();
    assert!(status["backends"][0].get("volumes").is_none(), "{status}");
    let (text, _) = openseat_hub::check::report(&plain.app.config).await;
    assert!(!text.contains("volumes:"), "{text}");

    let refusing = world_with("[storage]\nmeasured_quotas = false\nproject_ids = [5, 9]\n").await;
    let status = refusing.get("adm", STATUS).await.json();
    let volumes = &status["backends"][0]["volumes"];
    assert_eq!(volumes["quota"], Value::Null, "{status}");
    let reason = volumes["reason"].as_str().unwrap();
    assert!(
        reason.contains("storage.measured_quotas = true"),
        "{reason}"
    );

    let hub = world().await;
    let status = hub.get("adm", STATUS).await.json();
    assert_eq!(
        status["backends"][0]["volumes"]["quota"], "measured",
        "{status}"
    );
    let probe = Probe {
        limit: Duration::from_millis(200),
        slow: Some(Arc::new(|role, _| {
            (role == Role::Volumes).then(|| Duration::from_secs(3600))
        })),
        ..Probe::of(&hub.app)
    };
    let status = tokio::time::timeout(Duration::from_secs(20), status_with(&hub.app, &probe));
    let status = status.await.expect("the answer waits for no backend");
    assert_eq!(status.backends[0].volumes, None);
    assert_eq!(status.backends[0].unknown, ["volumes"]);
    assert!(status.unknown.contains(&"backends".to_owned()));
    assert!(status.database.available, "the rest is read");

    let (text, _) = openseat_hub::check::report(&hub.app.config).await;
    assert!(
        text.contains("backend `testing`: volumes, with quotas that are only"),
        "{text}"
    );
    assert!(!text.contains("PROBLEM: the volumes' directory"), "{text}");
    std::fs::remove_dir_all(hub.app.config.volumes_dir()).unwrap();
    let (text, ok) = openseat_hub::check::report(&hub.app.config).await;
    assert!(!ok);
    assert!(
        text.contains("the database has 1 volume(s) in it"),
        "{text}"
    );
}
