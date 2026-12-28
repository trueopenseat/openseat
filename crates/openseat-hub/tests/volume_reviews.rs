//! The reviews of a galaxy's volumes (GX5, task F1; design `dashboard.md`,
//! §5): a volume that is made, changed, deleted and restored, and mounted in
//! a space, each prepared by the dashboard's token, agreed to by the person
//! on the Hub's page and made by the handler of its route.

mod common;
#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use galaxy_world::{ANALYTICS, Answer, HERE, Hub, MINUTE, Prepared, world_on, world_with};
use openseat_dispatch::SystemClock;
use openseat_exec::fake::FakeBackend;
use openseat_exec::set::KindBackend;
use openseat_store::conformance;
use openseat_store::model::{Principal as Member, Space, Volume, VolumeState, VolumeStep};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, EventRepo, GalaxyRepo, ReviewRepo, SpaceRepo, VolumeRepo,
};
use openseat_types::{Error, ErrorCode};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const VOLUMES: &str = "/api/v1/galaxies/analytics/volumes";
const SHARED: &str = "/api/v1/galaxies/analytics/volumes/shared";
const MIB: u64 = 1024 * 1024;
/// Longer ago than a fresh sign-in is.
const STALE: i64 = 40 * MINUTE;
const MEASURED: &str = "[storage]\nmeasured_quotas = true\n\
    [galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n";

/// The world with two spaces of `analytics` and the volume `shared`.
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

async fn placed_space(hub: &Hub, name: &str) {
    let path = format!("{ANALYTICS}/spaces");
    let body = json!({"name": name, "type": "fastapi"});
    let made = hub.post("gpub", &path, body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = space(hub, name).await.id;
    hub.app
        .store
        .record_space_backend(id, "testing")
        .await
        .unwrap();
}

fn body_of(name: &str) -> Value {
    json!({"name": name, "kind": "process", "quota": 50 * MIB})
}

async fn volume(hub: &Hub, name: &str) {
    let made = hub.post("gown", VOLUMES, body_of(name)).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
}

async fn stored(hub: &Hub, name: &str) -> Option<Volume> {
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    let galaxy = galaxy.unwrap().id;
    hub.app.store.volume_by_name(galaxy, name).await.unwrap()
}

/// A mount, or its end, by the route.
async fn mounted(hub: &Hub, space: &str, read_only: Option<bool>) {
    let path = format!("{SHARED}/mounts/{space}");
    let token = hub.token("gown");
    let done = match read_only {
        Some(read_only) => {
            let body = json!({"path": "/mnt/shared", "read_only": read_only});
            hub.send(token, "PUT", &path, None, Some(body)).await
        }
        None => hub.send(token, "DELETE", &path, None, None).await,
    };
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
}

/// A change of the volume by its route, on the revision it has now.
async fn changed(hub: &Hub, method: &str, body: Option<Value>) {
    let revision = stored(hub, "shared").await.unwrap().revision;
    let done = hub.change("gown", method, SHARED, revision, body).await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
}

fn create(volume: Value) -> Value {
    json!({"changes": [{"kind": "volume_create", "galaxy": "analytics", "volume": volume}]})
}

fn act(kind: &str, volume: &str) -> Value {
    json!({"changes": [{"kind": kind, "galaxy": "analytics", "volume": volume}]})
}

fn update(update: Value) -> Value {
    let mut body = act("volume_update", "shared");
    body["changes"][0]["update"] = update;
    body
}

fn mount(space: &str, volume: &str, mount: Value) -> Value {
    let mut body = act("volume_mount", volume);
    body["space"] = json!(space);
    body["changes"][0]["mount"] = mount;
    body
}

fn at(path: &str, read_only: bool) -> Value {
    json!({"path": path, "read_only": read_only})
}

fn says(words: &[String], what: &str) {
    assert!(words.iter().any(|w| w.contains(what)), "{what}: {words:#?}");
}

fn says_not(words: &[String], what: &str) {
    let said = words.iter().any(|w| w.contains(what));
    assert!(!said, "{what}: {words:#?}");
}

/// The review is refused when it is prepared, as the route refuses.
async fn refused(hub: &Hub, who: &str, age: i64, body: Value, want: (u16, &str)) -> String {
    let (_, answer) = hub.ask_review(who, age, body.clone()).await;
    let Answer { status, code, .. } = &answer;
    let said = answer.message();
    assert_eq!(
        (status.as_u16(), code.as_deref()),
        (want.0, Some(want.1)),
        "{who}: {body}: {said}"
    );
    said
}

async fn refused_as(hub: &Hub, review: &Prepared, name: &str, code: &str, what: &str) {
    let (status, page) = hub.agree(review, name).await;
    assert!((400..500).contains(&status), "{what}: {status}: {page}");
    assert_eq!(hub.ended(review).await, code, "{what}: {page}");
}

const CHANGED: &str = "review.object_changed";

/// A volume from its creation to its restoration, each by a review whose page
/// names the volume and asks for its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_is_made_changed_deleted_and_restored_by_reviews() {
    let hub = world_with(MEASURED).await;
    let review = hub.prepared("gown", STALE, create(body_of("shared"))).await;
    assert_eq!(review.answer["strength"], "strong", "{}", review.answer);
    assert_eq!(
        review.answer["object"],
        json!({"kind": "volume", "name": "shared"})
    );
    let words = hub.words(&review).await;
    says(
        &words,
        "The galaxy analytics gets the volume shared with a quota of 50MiB",
    );
    says(&words, "a write above the quota is not stopped");
    says(&words, "Only one space at a time may write to it.");
    says(&words, "Agree once");
    assert!(stored(&hub, "shared").await.is_none());
    // The name to type is the volume's, not the galaxy's.
    let (status, page) = hub.agree(&review, "analytics").await;
    assert_eq!(status, 400, "{page}");
    assert!(page.contains("not the name of the volume"), "{page}");
    hub.agreed(&review, "shared").await;
    let made = stored(&hub, "shared").await.unwrap();
    assert_eq!(made.quota_bytes, 50 * 1024 * 1024);

    let wide = json!({"quota": 70 * MIB, "shared_writers": true});
    let review = hub.prepared("gown", STALE, update(wide)).await;
    let words = hub.words(&review).await;
    says(&words, "Its quota changes from 50MiB to 70MiB.");
    says(&words, "Several spaces may write to it at once");
    says(&words, "SQLite");
    says(&words, "No space mounts it.");
    hub.agreed(&review, "shared").await;
    let now = stored(&hub, "shared").await.unwrap();
    assert!(now.shared_writers);
    assert_eq!(now.quota_bytes, 70 * 1024 * 1024);

    let review = hub
        .prepared("gown", STALE, act("volume_delete", "shared"))
        .await;
    let words = hub.words(&review).await;
    says(
        &words,
        "The volume shared of the galaxy analytics is deleted",
    );
    says(&words, "Its files stay for 1d");
    refused_name(&hub, &review).await;
    hub.agreed(&review, "shared").await;
    let gone = stored(&hub, "shared").await.unwrap();
    assert!(gone.delete_after.is_some());

    // The restoration is for who manages the galaxies of the server, signed
    // in a moment ago.
    let restore = || act("volume_restore", "shared");
    refused(&hub, "gown", MINUTE, restore(), (403, "auth.forbidden")).await;
    let fresh = "auth.fresh_signin_required";
    refused(&hub, "adm", STALE, restore(), (403, fresh)).await;
    let review = hub.prepared("adm", MINUTE, restore()).await;
    let words = hub.words(&review).await;
    says(&words, "is restored with its files");
    says(&words, "Without this its files are removed after");
    hub.agreed(&review, "shared").await;
    let back = stored(&hub, "shared").await.unwrap();
    assert_eq!((back.id, back.delete_after), (made.id, None));

    hub.app.events.flush().await;
    let all = hub.app.store.list_events(None, None, 500).await.unwrap();
    for (kind, by) in [
        ("volume.created", "gown"),
        ("volume.resized", "gown"),
        ("volume.deleted", "gown"),
        ("volume.restored", "adm"),
    ] {
        let of: Vec<_> = all.iter().filter(|e| e.kind == kind).collect();
        assert_eq!(of.len(), 1, "{kind}: {of:?}");
        assert_eq!(of[0].actor_id, Some(hub.id_of(by).await), "{kind}");
        assert_eq!(of[0].source_addr, Some(HERE), "{kind}");
    }
}

/// Another name than the volume's agrees to nothing.
async fn refused_name(hub: &Hub, review: &Prepared) {
    let (status, page) = hub.agree(review, "analytics").await;
    assert_eq!(status, 400, "{page}");
    assert_eq!(hub.ended(review).await, "");
}

/// What the route refuses is refused before the page, and so is what would
/// change nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_volume_refuses_what_its_route_refuses() {
    let mut hub = world().await;
    mounted(&hub, "ingest", Some(false)).await;
    let invalid = (400, "request.invalid");
    let missing = (404, "volume.not_found");
    let with = |field: &str, value: Value| {
        let mut body = body_of("new");
        body[field] = value;
        create(body)
    };
    for (body, want) in [
        (create(body_of("shared")), (409, "conflict.name_taken")),
        (with("quota", json!(2048 * MIB)), (409, "galaxy.at_limit")),
        (with("quota", json!(0)), invalid),
        (with("kind", json!("systemd")), (409, "volume.unsupported")),
        (update(json!({})), invalid),
        (update(json!({"quota": 50 * MIB})), invalid),
        (
            update(json!({"quota": 2048 * MIB})),
            (409, "galaxy.at_limit"),
        ),
        (act("volume_delete", "shared"), (409, "volume.in_use")),
        (act("volume_delete", "nosuch"), missing),
        (mount("board", "nosuch", at("/mnt/x", true)), missing),
        (mount("board", "shared", Value::Null), missing),
        (
            mount("board", "shared", at("/etc", true)),
            (400, "volume.path_invalid"),
        ),
        (
            mount("board", "shared", at("/mnt/x", false)),
            (409, "volume.writer_taken"),
        ),
        (mount("ingest", "shared", at("/mnt/shared", false)), invalid),
        (
            mount("nosuch", "shared", at("/mnt/x", true)),
            (404, "galaxy.space_not_in"),
        ),
    ] {
        refused(&hub, "gown", STALE, body, want).await;
    }
    // One change alone.
    let mut two = mount("board", "shared", at("/mnt/x", true));
    let again = two["changes"][0].clone();
    two["changes"].as_array_mut().unwrap().push(again);
    refused(&hub, "gown", STALE, two, invalid).await;
    let mut two = act("volume_delete", "shared");
    let again = two["changes"][0].clone();
    two["changes"].as_array_mut().unwrap().push(again);
    refused(&hub, "gown", STALE, two, invalid).await;
    // A space without a backend has no volume.
    let path = format!("{ANALYTICS}/spaces");
    let fresh = json!({"name": "new", "type": "fastapi"});
    let made = hub.post("gpub", &path, fresh).await;
    assert_eq!(made.outcome(), (201, None));
    let body = mount("new", "shared", at("/mnt/x", true));
    let want = (409, "volume.backend_mismatch");
    refused(&hub, "gown", STALE, body, want).await;
    // A volume that is there is not restored.
    let body = act("volume_restore", "shared");
    refused(&hub, "adm", MINUTE, body, (409, "conflict.revision")).await;

    // Who may not. The mount needs a permission in the galaxy and one in the
    // space; an administrator has both by a fresh sign-in alone.
    let role = json!({
        "kind": "galaxy", "name": "keeper", "space_role": "viewer",
        "permissions": ["galaxy.open", "galaxy.volumes.manage"],
    });
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = hub.account("keeper", "publisher").await;
    hub.join("analytics", Member::User(id), "keeper").await;
    let forbidden = (403, "auth.forbidden");
    let onto = || mount("board", "shared", at("/mnt/x", true));
    let off = || mount("ingest", "shared", Value::Null);
    for body in [onto(), off()] {
        let said = refused(&hub, "keeper", STALE, body.clone(), forbidden).await;
        assert!(said.contains("`space.settings.edit`"), "{said}");
        let said = refused(&hub, "gpub", STALE, body.clone(), forbidden).await;
        assert!(said.contains("`galaxy.volumes.manage`"), "{said}");
        let fresh = (403, "auth.fresh_signin_required");
        refused(&hub, "adm", STALE, body.clone(), fresh).await;
        let hidden = (404, "galaxy.not_found");
        refused(&hub, "pub-plain", STALE, body, hidden).await;
    }
    for body in [
        create(body_of("new")),
        update(json!({"quota": MIB})),
        act("volume_delete", "shared"),
    ] {
        refused(&hub, "gmem", STALE, body.clone(), forbidden).await;
        refused(&hub, "pub-plain", STALE, body, (404, "galaxy.not_found")).await;
    }
}

/// A review of a volume makes nothing of what it shows when the volume, its
/// mounts or the space are not as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_volume_makes_nothing_after_a_change() {
    let hub = world().await;
    let quota = || update(json!({"quota": 60 * MIB}));
    let delete = || act("volume_delete", "shared");

    let (resize, end) = (
        hub.prepared("gown", STALE, quota()).await,
        hub.prepared("gown", STALE, delete()).await,
    );
    changed(&hub, "PATCH", Some(json!({"quota": 55 * MIB}))).await;
    refused_as(&hub, &resize, "shared", CHANGED, "another quota").await;
    refused_as(&hub, &end, "shared", CHANGED, "another quota").await;

    // A mount moves no revision of the volume.
    let resize = hub.prepared("gown", STALE, quota()).await;
    let end = hub.prepared("gown", STALE, delete()).await;
    let onto = || mount("board", "shared", at("/mnt/shared", true));
    let mounts = hub.prepared("gown", STALE, onto()).await;
    mounted(&hub, "ingest", Some(true)).await;
    refused_as(&hub, &resize, "shared", CHANGED, "a new mount").await;
    refused_as(&hub, &end, "shared", CHANGED, "a new mount").await;
    refused_as(&hub, &mounts, "board", CHANGED, "a new mount").await;
    let mounts = hub.prepared("gown", STALE, onto()).await;
    mounted(&hub, "ingest", Some(false)).await;
    refused_as(&hub, &mounts, "board", CHANGED, "it writes now").await;

    // The space changed, for a mount and for its end.
    let titled = async |name: &str| {
        let path = format!("/api/v1/spaces/{name}");
        let revision = space(&hub, name).await.revision;
        let body = Some(json!({"title": "Another"}));
        let done = hub.change("gown", "PATCH", &path, revision, body).await;
        assert!(done.status.is_success(), "{}", done.message());
    };
    let mounts = hub.prepared("gown", STALE, onto()).await;
    titled("board").await;
    refused_as(&hub, &mounts, "board", CHANGED, "the space changed").await;
    let ends = mount("ingest", "shared", Value::Null);
    let ends = hub.prepared("gown", STALE, ends).await;
    titled("ingest").await;
    refused_as(&hub, &ends, "ingest", CHANGED, "the space changed").await;
    let id = stored(&hub, "shared").await.unwrap().id;
    let kept = hub.app.store.mounts_of_volume(id).await.unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");

    // Deleted, restored and deleted again: another deletion.
    mounted(&hub, "ingest", None).await;
    changed(&hub, "DELETE", None).await;
    let restore = || act("volume_restore", "shared");
    let back = hub.prepared("adm", MINUTE, restore()).await;
    let path = format!("{SHARED}/restore");
    let restored = hub.post("adm", &path, json!({})).await;
    assert_eq!(restored.outcome(), (200, None));
    refused_as(&hub, &back, "shared", CHANGED, "it is restored").await;
    changed(&hub, "DELETE", None).await;
    let back = hub.prepared("adm", MINUTE, restore()).await;
    assert_eq!(hub.post("adm", &path, json!({})).await.status, 200);
    tokio::time::sleep(Duration::from_millis(5)).await;
    changed(&hub, "DELETE", None).await;
    refused_as(&hub, &back, "shared", CHANGED, "deleted again").await;
    assert_eq!(hub.post("adm", &path, json!({})).await.status, 200);

    // Who lost the permission makes nothing.
    let review = hub.prepared("gadm", STALE, quota()).await;
    let creation = hub.prepared("gadm", STALE, create(body_of("new"))).await;
    let onto = hub.prepared("gadm", STALE, onto()).await;
    let member = format!("{ANALYTICS}/members/user/gadm");
    let revision = hub.member_revision("user", "gadm").await;
    let lower = Some(json!({"role": "member"}));
    let done = hub.change("adm", "PUT", &member, revision, lower).await;
    assert!(done.status.is_success(), "{}", done.message());
    let gone = "auth.forbidden";
    refused_as(&hub, &review, "shared", gone, "a member").await;
    refused_as(&hub, &creation, "new", gone, "a member").await;
    refused_as(&hub, &onto, "board", gone, "a member").await;
    assert!(stored(&hub, "new").await.is_none());
    let same = stored(&hub, "shared").await.unwrap();
    assert_eq!(same.quota_bytes, 55 * 1024 * 1024);
}

/// Another volume, or another galaxy, that has the name now is not the one of
/// the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_volume_is_of_the_one_it_showed() {
    let hub = world().await;
    let first = stored(&hub, "shared").await.unwrap();
    let quota = update(json!({"quota": 60 * MIB}));
    let resize = hub.prepared("gown", STALE, quota).await;
    let end = hub
        .prepared("gown", STALE, act("volume_delete", "shared"))
        .await;
    let onto = mount("board", "shared", at("/mnt/x", true));
    let onto = hub.prepared("gown", STALE, onto).await;
    // Its time is over, and its files are gone.
    let (store, now) = (&hub.app.store, hub.app.now());
    let gone = store.delete_volume(first.id, first.revision, now - 1, now);
    gone.await.unwrap();
    for (from, step) in [
        (VolumeState::Deleting, VolumeStep::Remove),
        (VolumeState::Removing, VolumeStep::Removed),
    ] {
        store.step_volume(first.id, from, step, now).await.unwrap();
    }
    volume(&hub, "shared").await;
    let second = stored(&hub, "shared").await.unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(
        second.revision, first.revision,
        "the revision tells nothing"
    );
    refused_as(&hub, &resize, "shared", CHANGED, "another volume").await;
    refused_as(&hub, &end, "shared", CHANGED, "another volume").await;
    refused_as(&hub, &onto, "board", CHANGED, "another volume").await;
    assert_eq!(stored(&hub, "shared").await, Some(second));

    let mut new = create(body_of("new"));
    new["changes"][0]["galaxy"] = json!("finance");
    let review = hub.prepared("adm2", MINUTE, new).await;
    let finance = async || store.galaxy_by_name("finance").await.unwrap().unwrap();
    let old = finance().await;
    let path = "/api/v1/galaxies/finance";
    let done = hub.change("adm2", "DELETE", path, old.revision, None).await;
    assert!(done.status.is_success(), "{}", done.message());
    hub.galaxy("finance", "adm2").await;
    refused_as(&hub, &review, "new", CHANGED, "another galaxy").await;
    let made = store.volumes_of(finance().await.id).await.unwrap();
    assert!(made.is_empty(), "{made:?}");
}

/// The page of a mount says who else has the volume and what the space may
/// do with it, and asks for the name of the space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_is_mounted_and_unmounted_by_reviews() {
    let hub = world().await;
    changed(&hub, "PATCH", Some(json!({"shared_writers": true}))).await;
    mounted(&hub, "ingest", Some(false)).await;
    let reads = mount("board", "shared", at("/mnt/data", true));
    let review = hub.prepared("gown", STALE, reads).await;
    assert_eq!(review.answer["space"], "board", "{}", review.answer);
    let words = hub.words(&review).await;
    says(
        &words,
        "The space board mounts the volume shared of the galaxy analytics at /mnt/data to read.",
    );
    says(
        &words,
        "Other spaces mount the volume too: ingest (writes).",
    );
    says(&words, "can read every file in the volume.");
    says(&words, "does not keep a program from writing");
    says(&words, "The instances of the space that run are replaced.");
    let (status, page) = hub.agree(&review, "shared").await;
    assert_eq!(status, 400, "{page}");
    hub.agreed(&review, "board").await;

    let writes = mount("board", "shared", at("/mnt/data", false));
    let review = hub.prepared("gown", STALE, writes).await;
    let words = hub.words(&review).await;
    says(&words, "at /mnt/data to read and write.");
    says(&words, "Now it has it at /mnt/data to read.");
    says(&words, "change it and delete it");
    says(&words, "SQLite");
    hub.agreed(&review, "board").await;
    let volume = stored(&hub, "shared").await.unwrap();
    let board = space(&hub, "board").await.id;
    let of = async || hub.app.store.mounts_of_volume(volume.id).await.unwrap();
    let now = of().await;
    let now = now.iter().find(|m| m.space_id == board).unwrap();
    assert_eq!((now.path.as_str(), now.read_only), ("/mnt/data", false));

    let off = mount("board", "shared", Value::Null);
    let review = hub.prepared("gown", STALE, off).await;
    let words = hub.words(&review).await;
    says(&words, "The space board no longer mounts the volume shared");
    says(&words, "The files stay in the volume.");
    says_not(&words, "SQLite");
    hub.agreed(&review, "board").await;
    assert!(of().await.iter().all(|m| m.space_id != board));
}

/// The fake as the backend `testing`, whose volumes the store takes for those
/// of the kind `process`.
async fn world_of(fake: &FakeBackend) -> Hub {
    let given: Arc<dyn KindBackend> = Arc::new(fake.clone());
    let given = vec![("testing".to_owned(), given)];
    let extra = "[galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n";
    let hub = Hub::start_on(extra, given, Arc::new(SystemClock::new())).await;
    let hub = world_on(hub).await;
    openseat_store::testing_galaxies::write_backend_kind(&hub.app.store, "testing", "process")
        .await
        .unwrap();
    hub
}

/// The creation goes on without the browser and is made once; what the Hub
/// warns of afterwards is kept with the review, without a path of the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_creation_is_made_once_and_a_late_warning_is_kept() {
    let fake = FakeBackend::new();
    let hub = Arc::new(world_of(&fake).await);
    let review = hub.prepared("gown", STALE, create(body_of("shared"))).await;
    says(&hub.words(&review).await, "The file system stops a write");
    fake.hold_volume_creations(true);
    let review = Arc::new(review);
    let request = tokio::spawn({
        let (hub, review) = (Arc::clone(&hub), Arc::clone(&review));
        async move { hub.agree(&review, "shared").await }
    });
    until("it is being made", async || {
        stored(&hub, "shared").await.is_some()
    })
    .await;
    let (status, page) = hub.agree(&review, "shared").await;
    assert_eq!(status, 409, "{page}");
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(hub.ended(&review).await, "");
    fake.hold_volume_creations(false);
    until("it is made", async || hub.ended(&review).await == "done").await;
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    let all = hub.app.store.volumes_of(galaxy.unwrap().id).await.unwrap();
    assert_eq!(all.len(), 1, "{all:?}");

    let said = "cannot open `/mnt/pool/volumes`: denied";
    let error = Error::new(ErrorCode::InstanceLost, said);
    fake.set_volume_error("resize_volume", Some(error));
    let wide = update(json!({"quota": 60 * MIB}));
    let review = hub.prepared("gown", STALE, wide).await;
    let (status, page) = hub.agree(&review, "shared").await;
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("not in force yet"), "{page}");
    assert!(!page.contains("/mnt/pool"), "{page}");
    let row = hub.app.store.review(&review.id).await.unwrap().unwrap();
    let shown = openseat_hub::api::reviews::to_api(&row, hub.app.now()).unwrap();
    let shown = serde_json::to_value(shown).unwrap();
    assert_eq!(shown["state"], "done", "{shown}");
    assert!(shown.get("error").is_none(), "{shown}");
    let note = shown["note"].as_str().unwrap();
    assert!(note.contains("is tried again"), "{note}");
    assert!(!note.contains("/mnt/pool"), "{note}");
}

async fn until(what: &str, done: impl AsyncFn() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

/// Where instances run the mount is begun, and the review names the change
/// that replaces them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_replaces_instances_names_its_change() {
    let hub = world().await;
    let store = &hub.app.store;
    let board = space(&hub, "board").await;
    let bundle = conformance::bundle(&board, "a-hash");
    store.insert_bundle(&bundle).await.unwrap();
    let version = conformance::version(&bundle);
    let version = store.insert_version(&version).await.unwrap();
    openseat_store::testing_galaxies::write_running(store, board.id, version.id)
        .await
        .unwrap();
    let reads = mount("board", "shared", at("/mnt/data", true));
    let review = hub.prepared("gown", STALE, reads).await;
    let (status, page) = hub.agree(&review, "board").await;
    assert_eq!(status, 303, "{page}");
    assert_eq!(hub.ended(&review).await, "begun");
    let row = store.review(&review.id).await.unwrap().unwrap();
    let shown = openseat_hub::api::reviews::to_api(&row, hub.app.now()).unwrap();
    assert_eq!(shown.change_ids.len(), 1, "{shown:?}");
    let change = store.change(shown.change_ids[0]).await.unwrap().unwrap();
    assert_eq!(change.space_id, board.id);
}

/// Fifteen minutes after the sign-in no mount is made by a server role,
/// whatever the strength of its review: today each asks for the proof, so the
/// strength is given here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_asks_for_no_proof_still_needs_the_fresh_sign_in() {
    use openseat_hub::api::{Ctx, reviews};
    use openseat_types::api::reviews::Strength;
    let hub = world().await;
    let token = hub.dashboard("adm", STALE).await;
    let old = hub.app.auth.authenticate_bearer(&token, None).await;
    let old = old.unwrap().dashboard.unwrap().session;
    let perform_row = async |review: &Prepared, row: openseat_store::model::Review| {
        let ctx = Ctx {
            request_id: "test-request".to_owned(),
            client: HERE,
            https: false,
        };
        let mut person = hub.principal(&review.who).await.as_the_person();
        person.session = Some(row.session_id);
        let strength = |_: &[reviews::Stored]| Strength::Confirm;
        reviews::perform_at(&hub.app, person, ctx, &row, None, strength).await
    };
    let perform = async |review: &Prepared, lapsed: bool| {
        let row = hub.app.store.review(&review.id).await.unwrap();
        let mut row = row.unwrap();
        if lapsed {
            row.session_id = old;
        }
        perform_row(review, row).await
    };
    let id = stored(&hub, "shared").await.unwrap().id;
    let mounts = async || hub.app.store.mounts_of_volume(id).await.unwrap().len();
    for (mount_of, before) in [(at("/mnt/x", true), 0), (Value::Null, 1)] {
        let body = mount("board", "shared", mount_of);
        let review = hub.prepared("adm", MINUTE, body).await;
        let refused = perform(&review, true).await.unwrap_err();
        assert_eq!(refused.error.code.as_str(), "auth.fresh_signin_required");
        assert_eq!(mounts().await, before, "nothing is made");
        // Nor for a space that is not as the page showed it.
        let mut as_shown = hub.app.store.review(&review.id).await.unwrap().unwrap();
        as_shown.space_revision -= 1;
        let refused = perform_row(&review, as_shown).await.unwrap_err();
        assert_eq!(refused.error.code.as_str(), CHANGED);
        assert_eq!(mounts().await, before, "nothing is made");
        perform(&review, false).await.unwrap();
        assert_eq!(mounts().await, 1 - before);
    }
    // Who has no such role goes on.
    let body = mount("board", "shared", at("/mnt/x", true));
    let review = hub.prepared("gown", STALE, body).await;
    perform(&review, false).await.unwrap();
    assert_eq!(mounts().await, 1);
}
