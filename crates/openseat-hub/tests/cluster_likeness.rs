//! Piece 5.2b3: nodes must be alike where it matters (stage 5, §6).
//! Two nodes join one database. A node that differs from the one that
//! has been active longest, in an item that must be equal, is refused with
//! `node.mismatch` naming the item. A difference that is only shown is
//! not. They need a PostgreSQL server (`OPENSEAT_TEST_POSTGRES`) and the
//! feature `test-hooks`; without a server a test says so and passes.
#![cfg(feature = "test-hooks")]

#[path = "common/types_dir.rs"]
mod types_dir;

use openseat_hub::membership::{Facts, Membership, RuntimeLock};
use openseat_store::HubStore;
use openseat_store::repo::MemberRepo;
use openseat_store::testing_postgres::StoreAt;
use openseat_types::ErrorCode;
use openseat_types::config::HubConfig;
use openseat_types::paths::Layout;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A configuration whose keys and data directory are in `root`; `extra`
/// is added to the end.
fn config(root: &Path, keys: &str, extra: &str) -> HubConfig {
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/{keys}\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{extra}",
        root.display()
    ))
    .unwrap()
}

async fn join(
    store: &HubStore,
    config: &HubConfig,
    root: &Path,
    name: &str,
    platform: &str,
) -> Arc<Membership> {
    let lock = RuntimeLock::take_at(&root.join(format!("run-{name}")).join("lock"))
        .map_err(|refused| refused.message())
        .unwrap();
    Membership::join(
        store,
        config,
        Facts {
            name: name.to_owned(),
            platform: platform.to_owned(),
            lock,
            wait: Duration::ZERO,
            layout: Layout::new(root.join("data"), root.join(format!("run-{name}"))),
            pods: openseat_hub::membership::PodFacts::default(),
        },
    )
    .await
    .unwrap()
}

async fn refusal_of(membership: &Membership) -> String {
    let refusal = membership
        .check_alike()
        .await
        .expect_err("the node was found alike");
    assert_eq!(refusal.code, ErrorCode::NodeMismatch, "{refusal:?}");
    refusal.message
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_differs_in_what_must_be_equal_stays_joining_and_a_shown_difference_joins() {
    let dir = tempfile::tempdir().unwrap();
    let at = StoreAt::new(&dir.path().join("hub.db")).await;
    if matches!(at, StoreAt::Sqlite(_)) {
        eprintln!("OPENSEAT_TEST_POSTGRES names no server: the likeness test did not run");
        return;
    }
    let store = at.open(0).await.unwrap();
    let first_config = config(dir.path(), "keys", "");
    let first = join(
        &store,
        &first_config,
        dir.path(),
        "first",
        "ubuntu 24.04 x86_64",
    )
    .await;
    // The first node is the first: its values become the cluster's.
    first.check_alike().await.unwrap();
    first.activate().await.unwrap();

    // The same values: alike.
    let other = at.open(0).await.unwrap();
    let same = join(
        &other,
        &first_config,
        dir.path(),
        "same",
        "ubuntu 24.04 x86_64",
    )
    .await;
    same.check_alike().await.unwrap();
    // The rows say what each node recorded, and nothing of a key.
    let rows = store.members().await.unwrap();
    let recorded = &rows
        .iter()
        .find(|(member, _)| member.name == "first")
        .unwrap()
        .0
        .fingerprints;
    for item in [
        "signing_key",
        "secret_key",
        "platform",
        "data_dir",
        "cluster.run_grace",
    ] {
        assert!(recorded.contains_key(item), "{item}: {recorded:?}");
    }
    assert!(recorded.values().all(|value| value.len() == 64));

    let cases: [(&str, &str, &str, &str, &str); 2] = [
        (
            "signing key",
            "keys-b",
            "",
            "ubuntu 24.04 x86_64",
            "`signing_key`",
        ),
        ("platform", "keys", "", "debian 12 aarch64", "`platform`"),
    ];
    for (what, keys, extra, platform, item) in cases {
        if keys != "keys" {
            // A second key directory with keys of its own.
            let _ = openseat_secrets::Keys::load_or_create(&dir.path().join(keys)).unwrap();
        }
        let other = at.open(0).await.unwrap();
        let name = what.replace(' ', "-");
        let member = join(
            &other,
            &config(dir.path(), keys, extra),
            dir.path(),
            &name,
            platform,
        )
        .await;
        let text = refusal_of(&member).await;
        assert!(text.contains(item), "{what}: {text}");
        assert!(text.contains("`first`"), "{what}: {text}");
    }

    // A backend of another name: both names are in the refusal.
    let mut renamed = first_config.clone();
    renamed.backends[0].name = "other".into();
    let member = join(
        &at.open(0).await.unwrap(),
        &renamed,
        dir.path(),
        "renamed",
        "ubuntu 24.04 x86_64",
    )
    .await;
    let text = refusal_of(&member).await;
    assert!(
        text.contains("`backend.other`") && text.contains("`backend.testing`"),
        "{text}"
    );

    // The janitor's two waits: another value is refused.
    let mut slower = first_config.clone();
    slower.cluster.run_grace = openseat_types::units::Duration::from_mins(10);
    let member = join(
        &at.open(0).await.unwrap(),
        &slower,
        dir.path(),
        "slower",
        "ubuntu 24.04 x86_64",
    )
    .await;
    assert!(refusal_of(&member).await.contains("`cluster.run_grace`"));
    let mut longer = first_config.clone();
    longer.cluster.node_timeout = openseat_types::units::Duration::from_secs(45);
    let member = join(
        &at.open(0).await.unwrap(),
        &longer,
        dir.path(),
        "longer",
        "ubuntu 24.04 x86_64",
    )
    .await;
    assert!(refusal_of(&member).await.contains("`cluster.node_timeout`"));

    // The name of the balancer's cookie (C110): another name is refused.
    let mut renamed_cookie = first_config.clone();
    renamed_cookie.cluster.balancer_cookie = Some("SERVERID".to_owned());
    let member = join(
        &at.open(0).await.unwrap(),
        &renamed_cookie,
        dir.path(),
        "cookie",
        "ubuntu 24.04 x86_64",
    )
    .await;
    assert!(
        refusal_of(&member)
            .await
            .contains("`cluster.balancer_cookie`")
    );

    // Whether a publisher may bring a finished program (RS6, D6): a node
    // with the switch on is refused by a cluster without it.
    let member = join(
        &at.open(0).await.unwrap(),
        &config(dir.path(), "keys", "[rust]\nallow_binary = true\n"),
        dir.path(),
        "binaries",
        "ubuntu 24.04 x86_64",
    )
    .await;
    assert!(refusal_of(&member).await.contains("`rust.binary`"));

    // Whether a space is limited to one node is decided alike (C157):
    // the installation's default is refused when it differs ...
    let member = join(
        &at.open(0).await.unwrap(),
        &config(dir.path(), "keys", "[defaults.capacity]\nnodes = \"one\"\n"),
        dir.path(),
        "default-one",
        "ubuntu 24.04 x86_64",
    )
    .await;
    assert!(
        refusal_of(&member)
            .await
            .contains("`defaults.capacity.nodes`")
    );
    // ... and so are the operator's content type definitions as a whole
    // (C158(1)): one that sets `nodes` by an expression is no less
    // different than one that sets it by a text.
    // Definitions are read only from a directory that no other user can
    // change, on its whole path.
    let holder = types_dir::new();
    let types = holder.path();
    std::fs::write(
        types.join("alone.star"),
        "def plan(ctx):\n    return service_plan(defaults = capacity(nodes = pick()))\n",
    )
    .unwrap();
    let member = join(
        &at.open(0).await.unwrap(),
        &config(
            dir.path(),
            "keys",
            &format!("[content_types]\ndir = \"{}\"\n", types.display()),
        ),
        dir.path(),
        "type-one",
        "ubuntu 24.04 x86_64",
    )
    .await;
    assert!(refusal_of(&member).await.contains("`content_types.files`"));

    // The data directory's path: another path is refused.
    let mut moved = first_config.clone();
    moved.server.data_dir = dir.path().join("elsewhere");
    let member = join(
        &at.open(0).await.unwrap(),
        &moved,
        dir.path(),
        "moved",
        "ubuntu 24.04 x86_64",
    )
    .await;
    assert!(refusal_of(&member).await.contains("`data_dir`"));

    // An interpreter that only this node has is shown and does not refuse.
    let r_extra = config(
        dir.path(),
        "keys",
        "[[interpreters.r]]\nversion = \"4.4.1\"\npath = \"/nonexistent/R\"\n",
    );
    let shown = join(
        &at.open(0).await.unwrap(),
        &r_extra,
        dir.path(),
        "shown",
        "ubuntu 24.04 x86_64",
    )
    .await;
    shown.check_alike().await.unwrap();
}

/// [C158(1), C159] A `content-types reload` compares the definitions on
/// disk with those of the other active members: refused where none has the
/// same, unless `first`; allowed where one has the same, or none is another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_of_definitions_that_differ_from_the_cluster_s_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let at = StoreAt::new(&dir.path().join("hub.db")).await;
    if matches!(at, StoreAt::Sqlite(_)) {
        eprintln!("OPENSEAT_TEST_POSTGRES names no server: the likeness test did not run");
        return;
    }
    // Definitions are read only from a directory that no other user can
    // change, on its whole path.
    let holder = types_dir::new();
    let types = holder.path();
    std::fs::write(
        types.join("alone.star"),
        "def plan(ctx):\n    return None\n",
    )
    .unwrap();
    let with_types = config(
        dir.path(),
        "keys",
        &format!("[content_types]\ndir = \"{}\"\n", types.display()),
    );
    let first = join(
        &at.open(0).await.unwrap(),
        &with_types,
        dir.path(),
        "first",
        "ubuntu 24.04 x86_64",
    )
    .await;
    first.check_alike().await.unwrap();
    first.activate().await.unwrap();
    // Alone: whatever is on disk is the cluster's.
    assert!(!first.content_types_alike(&with_types, false).await.unwrap());

    let second = join(
        &at.open(0).await.unwrap(),
        &with_types,
        dir.path(),
        "second",
        "ubuntu 24.04 x86_64",
    )
    .await;
    second.check_alike().await.unwrap();
    // Unchanged: alike with the active node.
    assert!(
        !second
            .content_types_alike(&with_types, false)
            .await
            .unwrap()
    );

    // A file changed: refused, naming the item and the node; with `first`
    // it goes on and says that `first` was needed.
    std::fs::write(types.join("alone.star"), "def plan(ctx):\n    return 1\n").unwrap();
    let refusal = second
        .content_types_alike(&with_types, false)
        .await
        .expect_err("the reload was allowed");
    assert_eq!(refusal.code, ErrorCode::NodeMismatch, "{refusal:?}");
    assert!(
        refusal.message.contains("`content_types.files`"),
        "{refusal:?}"
    );
    assert!(refusal.message.contains("`first`"), "{refusal:?}");
    assert!(second.content_types_alike(&with_types, true).await.unwrap());
    // Nothing was recorded by the comparison.
    assert!(
        second
            .content_types_alike(&with_types, false)
            .await
            .is_err()
    );
    // The first node is compared with the active nodes other than itself:
    // there is none.
    assert!(!first.content_types_alike(&with_types, false).await.unwrap());
}

/// GX-33: every node keeps the volumes in one directory. A node that has
/// another, or other groups for them, does not join, and is told which key
/// to change; the default written out is no difference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_with_another_volumes_directory_does_not_join() {
    const HERE: &str = "ubuntu 24.04 x86_64";
    let dir = tempfile::tempdir().unwrap();
    let at = StoreAt::new(&dir.path().join("hub.db")).await;
    if matches!(at, StoreAt::Sqlite(_)) {
        eprintln!("OPENSEAT_TEST_POSTGRES names no server: the likeness test did not run");
        return;
    }
    let store = at.open(0).await.unwrap();
    let first = config(dir.path(), "keys", "");
    let first = join(&store, &first, dir.path(), "first", HERE).await;
    first.check_alike().await.unwrap();
    first.activate().await.unwrap();

    let root = dir.path().display();
    let cases = [
        (
            "elsewhere",
            format!("[storage]\nvolumes_dir = \"{root}/volumes\"\n"),
            Some("`storage.volumes_dir`"),
        ),
        (
            "groups",
            "[isolation]\nvolume_gids = [70000, 70999]\n".to_owned(),
            Some("`isolation.volume_gids`"),
        ),
        (
            "without",
            "[galaxies]\nenabled = false\n".to_owned(),
            Some("`galaxies.enabled`"),
        ),
        (
            "default",
            format!(
                "[storage]\nvolumes_dir = \"{root}/data/volumes\"\n[galaxies]\nenabled = true\n"
            ),
            None,
        ),
    ];
    for (name, extra, refused) in cases {
        let node = config(dir.path(), "keys", &extra);
        let node = join(&at.open(0).await.unwrap(), &node, dir.path(), name, HERE).await;
        match refused {
            Some(key) => {
                let said = refusal_of(&node).await;
                assert!(said.contains(key), "{key}: {said}");
            }
            None => node.check_alike().await.unwrap(),
        }
    }
}
