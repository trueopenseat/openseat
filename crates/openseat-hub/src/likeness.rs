//! What must be alike between the nodes of a cluster (stage 5, §6, piece
//! 5.2b3).
//!
//! Each member records a fingerprint of each item: for a key a hash of the
//! key with a fixed label, and for any other value a keyed hash (HMAC) of
//! the value under the cluster's secret key, so that a secret written
//! inline in the configuration cannot be guessed from the members' rows
//! (C142(3)). A joining node compares its fingerprints with those of the
//! active member that has been one longest. A difference in an enforced
//! item keeps it `joining`, with `node.mismatch` naming the item. An item
//! whose name begins with [`SHOWN`] is only reported: `openseat admin
//! nodes` shows each difference.

use crate::mounts::MountFacts;
use openseat_secrets::Keys;
use openseat_types::config::{
    CACHE_STRATEGY, CacheStrategy, GalaxiesConfig, HubConfig, IdRange, StorageConfig,
};
use serde::Serialize;
use std::collections::BTreeMap;

/// The names of items that are reported and never enforced begin with this.
pub const SHOWN: &str = "shown.";

/// An item in which a node differs from the cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub item: String,
    /// False for an item that is only shown.
    pub enforced: bool,
}

fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// The fingerprints of this node. `mount` is the mount of the data
/// directory, where it could be found. The platform is the identifier of
/// core §7.
pub fn fingerprints(
    config: &HubConfig,
    keys: &Keys,
    mount: Option<&MountFacts>,
    platform: &str,
) -> BTreeMap<String, String> {
    let mut found = keys.likeness();
    for (item, value) in items(config, mount, platform) {
        // Keyed under the cluster's secret key (C142(3)); without a
        // secret-encryption key nothing is recorded for the item.
        if let Some(fingerprint) = keys.likeness_of(&item, &value) {
            found.insert(item, fingerprint);
        }
    }
    found
}

/// The items and their values, before the values are made fingerprints.
fn items(
    config: &HubConfig,
    mount: Option<&MountFacts>,
    platform: &str,
) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut put = |item: &str, value: String| {
        found.insert(item.to_owned(), value);
    };
    put("platform", platform.to_owned());
    put(
        "data_dir",
        config.server.data_dir.to_string_lossy().into_owned(),
    );
    put("content.mode", json(&config.content.mode));
    put("content.domain", json(&config.content.domain));
    put("content.host", json(&config.content.host));
    // A notification sent by one holder of the lease and refused by the
    // next, or set on one node and refused on another, would be a fault
    // nobody could see (webhooks, C31).
    put("notifications.enabled", json(&config.notifications.enabled));
    put(
        "notifications.allow_hosts",
        json(&config.notifications.allow_hosts),
    );
    put(
        "notifications.allow_private_hosts",
        json(&config.notifications.allow_private_hosts),
    );
    // `server.hub_host` is not named by §6: it is part of the rest of
    // the configuration, which is shown and never enforced.
    put("cluster.node_timeout", json(&config.cluster.node_timeout));
    put("cluster.run_grace", json(&config.cluster.run_grace));
    // The name of the balancer's cookie (C110).
    put(
        "cluster.balancer_cookie",
        json(&config.cluster.balancer_cookie),
    );
    // What the cookie holds (piece 6.3-C): one node that computes
    // Traefik's value beside one that writes names would send browsers
    // where the balancer does not. Only when it is not the default, so
    // that the items of a cluster that does not use it are unchanged.
    if config.cluster.balancer_cookie_value != openseat_types::config::BalancerCookieValue::Node {
        put(
            "cluster.balancer_cookie_value",
            json(&config.cluster.balancer_cookie_value),
        );
    }
    // Whether a group may hold `admin` (roles AC-16): one node that reads
    // it as on beside one that reads it as off would give the same group
    // different power. Only when it is on, so that the items of an
    // installation that does not use it are unchanged.
    if config.auth.groups_may_hold_admin {
        put("auth.groups_may_hold_admin", json(&true));
    }
    // Whether a publisher may bring a finished program, and how large (RS6):
    // one node that takes it beside one that does not would answer the same
    // upload differently. Only when the table is changed, so that an upgraded
    // node with the defaults is like the older ones (D6).
    if !config.rust.is_default() {
        put("rust.binary", json(&config.rust));
    }
    // What a build may reuse (RS-22): one node that keeps what another says
    // is never kept would make both wrong. Only when it is not `none`, as
    // above.
    if config.cache.strategy != CacheStrategy::None {
        put(CACHE_STRATEGY, json(&config.cache.strategy));
    }
    volume_items(config, &mut put);
    // Whether a space is limited to one node is decided alike on every
    // node (C157): the installation's default, and the operator's content
    // type definitions as a whole (C158(1)).
    put(
        "defaults.capacity.nodes",
        json(&config.defaults.capacity.nodes),
    );
    put(CONTENT_TYPES, content_type_files(config));
    // The kind of the shared file system, and for NFS its major version.
    let (kind, major) = match mount {
        Some(mount) => (mount_kind_text(mount.kind.clone()), mount.nfs_major),
        None => ("unknown".to_owned(), None),
    };
    put("filesystem.kind", kind);
    put(
        "filesystem.nfs_major",
        major.map(|major| major.to_string()).unwrap_or_default(),
    );
    // For each backend: its name, its kind, and the id range that owns a
    // space's files. The name is in the item, so a backend that one node
    // lacks is named.
    for backend in &config.backends {
        let range = backend.id_range_text(&config.isolation);
        put(
            &format!("backend.{}", backend.name),
            format!("{} {range}", json(&backend.kind)),
        );
    }
    // Only shown.
    put(
        &format!("{SHOWN}release"),
        openseat_types::VERSION.to_owned(),
    );
    put(&format!("{SHOWN}interpreters"), json(&config.interpreters));
    put(&format!("{SHOWN}tools"), json(&config.tools));
    put(
        &format!("{SHOWN}mount_options"),
        mount
            .map(|mount| mount.options.join(","))
            .unwrap_or_default(),
    );
    put(&format!("{SHOWN}images"), images_of(config));
    put(&format!("{SHOWN}deadlines"), deadlines_of(config));
    put(
        &format!("{SHOWN}configuration"),
        rest_of_configuration(config),
    );
    found
}

/// What the nodes must read alike of galaxies and their volumes (galaxies,
/// part A §9): a volume that one node makes is found, counted, kept and
/// removed by another. Each only when it is not the default, so that the
/// items of an installation without volumes are unchanged. The groups of a
/// `podman` entry are in the item of that backend, and in none here.
fn volume_items(config: &HubConfig, put: &mut impl FnMut(&str, String)) {
    let (galaxies, usual) = (&config.galaxies, GalaxiesConfig::default());
    let mut differs = |item: &str, value: String, default: String| {
        if value != default {
            put(item, value);
        }
    };
    differs(
        openseat_types::config::GALAXIES_ENABLED,
        json(&galaxies.enabled),
        json(&usual.enabled),
    );
    differs("galaxies.max", json(&galaxies.max), json(&usual.max));
    differs(
        "galaxies.reserved_names",
        json(&galaxies.reserved_names),
        json(&usual.reserved_names),
    );
    differs(
        "galaxies.volume_scan_interval",
        json(&galaxies.volume_scan_interval),
        json(&usual.volume_scan_interval),
    );
    differs(
        "galaxies.volume_hold",
        json(&galaxies.volume_hold),
        json(&usual.volume_hold),
    );
    differs(
        "galaxies.default_bounds",
        json(&galaxies.default_bounds),
        json(&usual.default_bounds),
    );
    let (storage, usual) = (&config.storage, StorageConfig::default());
    // The directory in use, so that the default written out is no difference.
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    differs(
        "storage.volumes_dir",
        text(&config.volumes_dir()),
        text(
            &config
                .server
                .data_dir
                .join(openseat_types::paths::VOLUMES_DIR_NAME),
        ),
    );
    differs(
        "storage.measured_quotas",
        json(&storage.measured_quotas),
        json(&usual.measured_quotas),
    );
    differs(
        "storage.project_ids",
        json(&storage.project_ids),
        json(&usual.project_ids),
    );
    differs(
        "isolation.volume_gids",
        json(&config.isolation.volume_gids),
        json(&None::<IdRange>),
    );
}

/// The name of the item for the operator's content type definitions.
pub const CONTENT_TYPES: &str = "content_types.files";

/// The operator's content type definitions as the likeness sees them
/// (C158(1)): each file's name and a digest of its whole text, so that
/// whatever a definition sets, by a text or by an expression, is the
/// same on every node. The definitions are not evaluated here (the
/// Hub's own process is never the first to evaluate a text). A file that
/// cannot be read counts by its name alone; a directory that cannot be
/// read holds none.
fn content_type_files(config: &HubConfig) -> String {
    use sha2::{Digest, Sha256};
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(files) = crate::content_dir::read(&config.content_types.dir) {
        for file in files {
            let digest = match &file.text {
                Ok(text) => Sha256::digest(text.as_bytes())
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
                Err(_) => String::from("unreadable"),
            };
            found.insert(file.file_name, digest);
        }
    }
    json(&found)
}

/// The fingerprint of this node's content type definitions, for the
/// comparison at a reload.
pub fn content_types_fingerprint(config: &HubConfig, keys: &Keys) -> Option<String> {
    keys.likeness_of(CONTENT_TYPES, &content_type_files(config))
}

/// The items in which `own` differs from `cluster`, enforced first, each
/// group by name. An item that one has and the other lacks differs. A
/// `cluster` that recorded none (a member of a release before the piece)
/// differs in nothing.
pub fn differences(
    own: &BTreeMap<String, String>,
    cluster: &BTreeMap<String, String>,
) -> Vec<Difference> {
    if cluster.is_empty() || own.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Difference> = own
        .keys()
        .chain(cluster.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|item| own.get(*item) != cluster.get(*item))
        .map(|item| Difference {
            item: item.clone(),
            enforced: !item.starts_with(SHOWN),
        })
        .collect();
    out.sort_by_key(|difference| !difference.enforced);
    out
}

/// The text of a refusal that names the enforced items, or `None`.
pub fn mismatch_text(differences: &[Difference], against: &str) -> Option<String> {
    let items: Vec<String> = differences
        .iter()
        .filter(|difference| difference.enforced)
        .map(|difference| format!("`{}`", difference.item))
        .collect();
    if items.is_empty() {
        return None;
    }
    Some(format!(
        "this node is not like the cluster in {}: the active node `{against}`, which has been a \
         member longest, has other values. Make them equal on this node (the keys, the \
         configuration or the mount), then start it again",
        items.join(", ")
    ))
}

/// The text of a kind of mount in the fingerprints. It is fixed here,
/// and is not the `Debug` text of the variant, which a later release may
/// change: a variant renamed then must not change the fingerprint of a
/// value that did not change.
fn mount_kind_text(kind: crate::mounts::Kind) -> String {
    match kind {
        crate::mounts::Kind::Local => "local",
        crate::mounts::Kind::Nfs => "nfs",
        crate::mounts::Kind::GlusterFs => "glusterfs",
        crate::mounts::Kind::OtherNetwork => "other-network",
    }
    .to_owned()
}

/// The images of the backends that run content in images, by name and
/// reference: the ids they are found under. Reported, not enforced: a
/// node that was given another image still joins, and `admin nodes`
/// shows the difference (C136(4)).
fn images_of(config: &HubConfig) -> String {
    config
        .images
        .iter()
        .map(|image| format!("{} {}", image.name, image.reference))
        .collect::<Vec<String>>()
        .join("\n")
}

/// Whether each backend can set a deadline for a run (§4). Reported,
/// not enforced.
fn deadlines_of(config: &HubConfig) -> String {
    config
        .backends
        .iter()
        .map(|backend| {
            format!(
                "{} {}",
                backend.name,
                if backend.kind.can_set_deadline() {
                    "yes"
                } else {
                    "no"
                }
            )
        })
        .collect::<Vec<String>>()
        .join("\n")
}

/// The rest of the configuration: the tables that say how the
/// installation behaves, without the node's own settings and without the
/// values that have an item of their own. Reported, not enforced.
fn rest_of_configuration(config: &HubConfig) -> String {
    let mut parts = vec![
        part("access", &config.access, &[]),
        part("auth", &config.auth, &[]),
        part("builds", &config.builds, &[]),
        part("content", &config.content, &["mode", "domain", "host"]),
        part("content_types", &config.content_types, &[]),
        part(
            "database",
            &config.database,
            &[
                "password_file",
                "tls_ca_file",
                "tls_client_cert",
                "tls_client_key",
            ],
        ),
        part("defaults", &config.defaults, &[]),
        part("dispatch", &config.dispatch, &[]),
        part("email", &config.email, &[]),
        part("extensions", &config.extensions, &[]),
        part("integrations", &config.integrations, &[]),
        // `namespace` names the units and paths of this node alone (C156).
        part(
            "isolation",
            &config.isolation,
            &["uid_range", "namespace", "volume_gids"],
        ),
        part("limits", &config.limits, &[]),
        part("repositories", &config.repositories, &[]),
        part("retention", &config.retention, &[]),
        part("safeguards", &config.safeguards, &[]),
        part(
            "server",
            &config.server,
            &[
                "listen",
                "tls_cert",
                "tls_key",
                "trusted_proxies",
                "outbound_proxy",
                "data_dir",
                "keys_dir",
            ],
        ),
        part("sources", &config.sources, &[]),
        part("telemetry", &config.telemetry, &[]),
        part(
            "cluster",
            &config.cluster,
            &[
                "node_timeout",
                "run_grace",
                "balancer_cookie",
                "balancer_cookie_value",
            ],
        ),
    ];
    // Only when it is set, so that an upgraded node with the defaults is
    // like the older ones.
    if !config.elixir.is_default() {
        parts.push(part("elixir", &config.elixir, &[]));
    }
    if !config.cache.is_default() {
        parts.push(part("cache", &config.cache, &["strategy"]));
    }
    serde_json::to_string(&parts).unwrap_or_default()
}

/// One table of the configuration as a JSON value, without the keys that
/// are the node's own or that have an item of their own.
fn part<T: Serialize>(name: &str, value: &T, without: &[&str]) -> (String, serde_json::Value) {
    let mut value = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
    if let Some(object) = value.as_object_mut() {
        for key in without {
            object.remove(*key);
        }
    }
    (name.to_owned(), value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::units::ByteSize;

    /// Any two maps of items for [`differences`]: it compares the strings,
    /// whatever made them.
    fn map(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(k, v)| ((*k).to_owned(), format!("{k}={v}")))
            .collect()
    }

    #[test]
    fn an_enforced_difference_is_named_and_a_shown_one_is_not_enforced() {
        let cluster = map(&[("data_dir", "/a"), ("shown.interpreters", "r4.3")]);
        let own = map(&[("data_dir", "/b"), ("shown.interpreters", "r4.3 r4.4")]);
        let found = differences(&own, &cluster);
        assert_eq!(
            found,
            vec![
                Difference {
                    item: "data_dir".into(),
                    enforced: true
                },
                Difference {
                    item: "shown.interpreters".into(),
                    enforced: false
                },
            ]
        );
        let text = mismatch_text(&found, "n1").unwrap();
        assert!(
            text.contains("`data_dir`") && !text.contains("interpreters"),
            "{text}"
        );
        let shown_only = differences(&map(&[("shown.tools", "x")]), &map(&[("shown.tools", "y")]));
        assert_eq!(mismatch_text(&shown_only, "n1"), None);
    }

    /// Webhooks W4: a notification sent by one lease holder and not the
    /// next would be a fault nobody could see, so a node that differs in a
    /// `notifications.*` key stays joining, and the refusal names the key.
    #[test]
    fn nodes_that_differ_in_a_notifications_key_are_refused_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let plain = fingerprints(&config(), &keys, None, "p");
        type Change = fn(&mut HubConfig);
        let changes: [(&str, Change); 3] = [
            ("notifications.enabled", |c| c.notifications.enabled = true),
            ("notifications.allow_hosts", |c| {
                c.notifications.allow_hosts = vec!["alerts.example.com".to_owned()];
            }),
            ("notifications.allow_private_hosts", |c| {
                c.notifications.allow_private_hosts =
                    vec!["alerts.internal.example.com".to_owned()];
            }),
        ];
        for (item, change) in changes {
            let mut other = config();
            change(&mut other);
            let other = fingerprints(&other, &keys, None, "p");
            let found = differences(&other, &plain);
            assert!(
                found.iter().any(|d| d.item == item && d.enforced),
                "{item}: {found:?}"
            );
            let text = mismatch_text(&found, "n1").unwrap();
            assert!(text.contains(&format!("`{item}`")), "{text}");
        }
    }

    #[test]
    fn an_item_that_only_one_side_has_differs() {
        let found = differences(
            &map(&[("backend.a", "k"), ("backend.b", "k")]),
            &map(&[("backend.a", "k")]),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].item, "backend.b");
    }

    #[test]
    fn a_member_that_recorded_nothing_is_not_compared() {
        let own = map(&[("data_dir", "/a")]);
        assert!(differences(&own, &BTreeMap::new()).is_empty());
        assert!(differences(&BTreeMap::new(), &own).is_empty());
    }

    fn config() -> HubConfig {
        HubConfig::parse(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"/srv/data\"\nkeys_dir = \"/srv/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
        )
        .unwrap()
    }

    fn nfs(major: Option<u32>, options: &[&str]) -> MountFacts {
        MountFacts {
            point: "/srv".into(),
            kind: crate::mounts::Kind::Nfs,
            fs_type: "nfs4".into(),
            nfs_major: major,
            options: options.iter().map(|o| (*o).to_owned()).collect(),
            source: None,
            root: None,
        }
    }

    #[test]
    fn what_the_balancer_cookie_holds_is_enforced_and_its_default_adds_no_item() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let mut named = config();
        named.cluster.balancer_cookie = Some("openseat_lb".to_owned());
        let mut traefik = named.clone();
        traefik.cluster.balancer_cookie_value =
            openseat_types::config::BalancerCookieValue::Traefik;
        let named = fingerprints(&named, &keys, None, "p");
        let traefik = fingerprints(&traefik, &keys, None, "p");
        // A member of an earlier release recorded no such item: the
        // default records none either, so the two are alike.
        assert!(!named.contains_key("cluster.balancer_cookie_value"));
        let enforced: Vec<String> = differences(&traefik, &named)
            .into_iter()
            .filter(|d| d.enforced)
            .map(|d| d.item)
            .collect();
        assert_eq!(enforced, vec!["cluster.balancer_cookie_value"]);
    }

    #[test]
    fn admin_through_groups_is_an_item_only_when_it_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let off = config();
        let mut on = off.clone();
        on.auth.groups_may_hold_admin = true;
        let off = fingerprints(&off, &keys, None, "p");
        let on = fingerprints(&on, &keys, None, "p");
        assert!(!off.contains_key("auth.groups_may_hold_admin"));
        assert!(on.contains_key("auth.groups_may_hold_admin"));
        let enforced: Vec<String> = differences(&on, &off)
            .into_iter()
            .filter(|d| d.enforced)
            .map(|d| d.item)
            .collect();
        assert_eq!(enforced, vec!["auth.groups_may_hold_admin"]);
    }

    #[test]
    fn the_kind_of_the_file_system_and_its_nfs_major_version_are_compared() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let config = config();
        let v4 = fingerprints(&config, &keys, Some(&nfs(Some(4), &["rw"])), "p");
        let v3 = fingerprints(&config, &keys, Some(&nfs(Some(3), &["rw"])), "p");
        let local = fingerprints(&config, &keys, None, "p");
        let names = |a: &BTreeMap<String, String>, b: &BTreeMap<String, String>| {
            differences(a, b)
                .into_iter()
                .filter(|d| d.enforced)
                .map(|d| d.item)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&v3, &v4), vec!["filesystem.nfs_major"]);
        assert_eq!(
            names(&local, &v4),
            vec!["filesystem.kind", "filesystem.nfs_major"]
        );
        // Mount options are shown, not enforced.
        let slow = fingerprints(&config, &keys, Some(&nfs(Some(4), &["rw", "soft"])), "p");
        assert!(names(&slow, &v4).is_empty());
        assert_eq!(
            differences(&slow, &v4),
            vec![Difference {
                item: "shown.mount_options".into(),
                enforced: false
            }]
        );
        // The keys of two directories differ; the same keys are equal.
        let other = tempfile::tempdir().unwrap();
        let other_keys = Keys::load_or_create(other.path()).unwrap();
        let strange = fingerprints(&config, &other_keys, None, "p");
        // Other keys key every other fingerprint as well (C142(3)): the
        // node differs in every item that must be equal.
        let enforced: Vec<String> = local
            .keys()
            .filter(|item| !item.starts_with(SHOWN))
            .cloned()
            .collect();
        assert_eq!(names(&strange, &local), enforced);
        assert!(
            fingerprints(&config, &Keys::load(dir.path()).unwrap(), None, "p") == local,
            "the same keys and values give the same fingerprints"
        );
    }

    #[test]
    fn the_fingerprint_does_not_show_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let mut secret_place = config();
        secret_place.server.data_dir = "/srv/secret-place".into();
        let one = fingerprints(&secret_place, &keys, None, "p");
        assert!(!one["data_dir"].contains("secret"));
        assert_eq!(one["data_dir"].len(), 64);
        // Without the cluster's secret key the same value has another
        // fingerprint, so the rows cannot be used to try guesses of it.
        let other = tempfile::tempdir().unwrap();
        let other_keys = Keys::load_or_create(other.path()).unwrap();
        let two = fingerprints(&secret_place, &other_keys, None, "p");
        assert_ne!(one["data_dir"], two["data_dir"]);
    }

    /// [C136(6)] The Low points of the review that are in this file:
    /// `server.hub_host` is not named by §6, so a node that differs in
    /// it is shown the difference and joins; and the text of a kind of
    /// mount is fixed here, not the `Debug` text of the variant.
    #[test]
    fn hub_host_is_shown_and_the_text_of_a_mount_kind_is_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let plain = fingerprints(&config(), &keys, None, "p");
        let mut other = config();
        other.server.hub_host = "hub.example".to_owned();
        let other = fingerprints(&other, &keys, None, "p");
        assert_eq!(
            differences(&other, &plain),
            vec![Difference {
                item: "shown.configuration".into(),
                enforced: false
            }]
        );
        assert_eq!(mount_kind_text(crate::mounts::Kind::Local), "local");
        assert_eq!(mount_kind_text(crate::mounts::Kind::Nfs), "nfs");
        assert_eq!(mount_kind_text(crate::mounts::Kind::GlusterFs), "glusterfs");
        assert_eq!(
            mount_kind_text(crate::mounts::Kind::OtherNetwork),
            "other-network"
        );
    }

    /// RS6, D6: at its default `[rust]` makes no item, so an upgraded node
    /// is like the older ones; changed, it is an enforced one, also against
    /// a member that has no such item.
    #[test]
    fn a_switch_at_its_default_is_no_item_of_the_likeness() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let plain = fingerprints(&config(), &keys, None, "p");
        assert!(!plain.keys().any(|item| item.contains("rust")), "{plain:?}");
        let with = |change: fn(&mut openseat_types::config::RustConfig)| {
            let mut other = config();
            change(&mut other.rust);
            fingerprints(&other, &keys, None, "p")
        };
        let on = with(|rust| rust.allow_binary = true);
        let smaller = with(|rust| rust.binary_max_size = ByteSize::from_mib(2));
        let both = with(|rust| {
            rust.allow_binary = true;
            rust.binary_max_size = ByteSize::from_mib(2);
        });
        // Each differs from each other one, in this item alone.
        let all = [&plain, &on, &smaller, &both];
        for (i, own) in all.iter().enumerate() {
            for (j, cluster) in all.iter().enumerate() {
                let found = differences(own, cluster);
                let one = Difference {
                    item: "rust.binary".into(),
                    enforced: true,
                };
                let want = if i == j { vec![] } else { vec![one] };
                assert_eq!(found, want, "{i} beside {j}");
            }
        }
    }

    /// At its defaults `[cache]` is in no item, so an upgraded node is like the
    /// older ones. The strategy is enforced once it is not `none`; the size is
    /// only shown.
    #[test]
    fn the_cache_strategy_is_enforced_and_its_default_adds_no_item() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let kind = openseat_types::config::BackendKind::Systemd;
        let plain = items_with(&keys, kind, |_| ());
        assert!(!plain.contains_key("cache.strategy"));
        let curated = items_with(&keys, kind, |c| c.cache.strategy = CacheStrategy::Curated);
        assert_eq!(enforced_names(&curated, &plain), ["cache.strategy"]);
        assert_eq!(enforced_names(&plain, &curated), ["cache.strategy"]);
        let size = items_with(&keys, kind, |c| c.cache.max_size = ByteSize::from_mib(1));
        let want = Difference {
            item: "shown.configuration".to_owned(),
            enforced: false,
        };
        assert_eq!(differences(&size, &plain), [want]);
        let written = items(&config(), None, "p").remove("shown.configuration");
        assert!(!written.unwrap().contains("cache\",{"));
    }

    /// At its defaults `[elixir]` is in no item, so an upgraded node is like
    /// the older ones; changed, the difference is shown and not enforced.
    #[test]
    fn the_elixir_table_is_shown_once_it_is_set() {
        let plain = config();
        assert!(!rest_of_configuration(&plain).contains("elixir"));
        assert!(!json(&plain.interpreters).contains("elixir"));
        let mut other = config();
        other.elixir.migrate_timeout = "20m".parse().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let found = differences(
            &fingerprints(&other, &keys, None, "p"),
            &fingerprints(&plain, &keys, None, "p"),
        );
        let shown = Difference {
            item: "shown.configuration".into(),
            enforced: false,
        };
        assert_eq!(found, [shown]);
    }

    /// [C136(4)] The three items of §6 that are only shown and were not
    /// recorded: the images, whether each backend can set a deadline, and
    /// the rest of the configuration. A node that differs in one of them
    /// joins, and `admin nodes` shows the difference.
    #[test]
    fn the_images_the_deadlines_and_the_rest_of_the_configuration_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let plain = fingerprints(&config(), &keys, None, "p");
        for item in ["shown.images", "shown.deadlines", "shown.configuration"] {
            assert!(plain.contains_key(item), "{item}: {plain:?}");
        }
        let shown = |a: &BTreeMap<String, String>, b: &BTreeMap<String, String>| {
            differences(a, b)
                .into_iter()
                .map(|difference| (difference.item, difference.enforced))
                .collect::<Vec<_>>()
        };

        // A backend that runs images: one image, and a kind that can set
        // a deadline.
        let with_images = HubConfig::parse(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"/srv/data\"\nkeys_dir = \"/srv/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"podman\"\ndefault = true\n\
             [[images]]\nname = \"default\"\nreference = \"localhost/openseat-base:1\"\n",
        )
        .unwrap();
        let images = fingerprints(&with_images, &keys, None, "p");
        // The image and the deadline are shown and never enforced; the
        // backend of another kind is enforced, as it was.
        assert_eq!(
            shown(&images, &plain),
            vec![
                ("backend.testing".to_owned(), true),
                ("shown.deadlines".to_owned(), false),
                ("shown.images".to_owned(), false),
            ]
        );

        // A setting that has no item of its own changes the rest of the
        // configuration, and is shown.
        let mut other = config();
        other.access.max_stale = openseat_types::units::Duration::from_mins(10);
        let other = fingerprints(&other, &keys, None, "p");
        assert_eq!(
            shown(&other, &plain),
            vec![("shown.configuration".to_owned(), false)]
        );

        // A value that has an item of its own does not change it.
        let mut slower = config();
        slower.cluster.node_timeout = openseat_types::units::Duration::from_secs(45);
        let slower = fingerprints(&slower, &keys, None, "p");
        assert_eq!(slower["shown.configuration"], plain["shown.configuration"]);
        assert_eq!(
            shown(&slower, &plain),
            vec![("cluster.node_timeout".to_owned(), true)]
        );
    }

    /// [6.3-B, C36] A backend of the `kubernetes` kind is shown as one
    /// that sets a deadline for a run: the agent of each pod holds it.
    #[test]
    fn a_kubernetes_backend_is_shown_as_setting_a_deadline() {
        let mut config = config();
        config.backends[0].kind = openseat_types::config::BackendKind::Kubernetes;
        let name = config.backends[0].name.clone();
        assert_eq!(
            deadlines_of(&config).lines().next(),
            Some(format!("{name} yes").as_str())
        );
    }

    /// An upgraded node beside one of the release before galaxies: what an
    /// installation without volumes records is what it always was. The values
    /// were written down from the code before the items of volumes came.
    #[test]
    fn the_fingerprint_without_volumes_is_the_one_of_before() {
        let mut found = items(&config(), None, "p");
        assert_eq!(
            found.remove("shown.release").as_deref(),
            Some(openseat_types::VERSION)
        );
        // The rest is shown and not enforced; other keys may join it. No key
        // of galaxies and volumes does.
        let rest = found.remove("shown.configuration").unwrap();
        for word in ["volume", "galax", "storage", "quota"] {
            assert!(!rest.contains(word), "{word}: {rest}");
        }
        // What tools the release pins is no part of this.
        assert!(found.remove("shown.tools").is_some());
        let want = [
            ("backend.testing", "\"process\" "),
            ("cluster.balancer_cookie", "null"),
            ("cluster.node_timeout", "\"30s\""),
            ("cluster.run_grace", "\"5m\""),
            ("content.domain", "\"apps.test\""),
            ("content.host", "null"),
            ("content.mode", "\"subdomain\""),
            ("content_types.files", "{}"),
            ("data_dir", "/srv/data"),
            ("defaults.capacity.nodes", "\"any\""),
            ("filesystem.kind", "unknown"),
            ("filesystem.nfs_major", ""),
            ("notifications.allow_hosts", "[]"),
            ("notifications.allow_private_hosts", "[]"),
            ("notifications.enabled", "false"),
            ("platform", "p"),
            ("shown.deadlines", "testing no"),
            ("shown.images", ""),
            (
                "shown.interpreters",
                "{\"python\":[{\"version\":\"3.1\",\"path\":\"/nonexistent/python3\"}],\"r\":[]}",
            ),
            ("shown.mount_options", ""),
        ];
        let want = want.map(|(item, value)| (item.to_owned(), value.to_owned()));
        assert_eq!(found, BTreeMap::from(want));
    }

    /// Each key of galaxies and volumes is an item of its own, enforced, and
    /// changes no other.
    #[test]
    fn each_key_of_volumes_is_enforced_and_its_default_adds_no_item() {
        use openseat_types::units::Duration;
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        let kind = openseat_types::config::BackendKind::Systemd;
        let plain = items_with(&keys, kind, |_| ());
        type Change = fn(&mut HubConfig);
        let changes: [(&str, Change); 10] = [
            ("galaxies.enabled", |c| c.galaxies.enabled = false),
            ("galaxies.max", |c| c.galaxies.max = 5),
            ("galaxies.reserved_names", |c| {
                c.galaxies.reserved_names = vec!["legal".to_owned()];
            }),
            ("galaxies.volume_scan_interval", |c| {
                c.galaxies.volume_scan_interval = Duration::from_mins(20);
            }),
            ("galaxies.volume_hold", |c| {
                c.galaxies.volume_hold = Duration::from_mins(60);
            }),
            ("galaxies.default_bounds", |c| {
                c.galaxies.default_bounds.volume_quota = ByteSize::from_bytes(1);
            }),
            ("storage.volumes_dir", |c| {
                c.storage.volumes_dir = Some("/srv/volumes".into());
            }),
            ("storage.measured_quotas", |c| {
                c.storage.measured_quotas = true
            }),
            ("storage.project_ids", |c| {
                c.storage.project_ids = Some([70_000, 70_999]);
            }),
            ("isolation.volume_gids", |c| {
                c.isolation.volume_gids = Some([80_000, 80_999]);
            }),
        ];
        for (item, change) in changes {
            assert!(!plain.contains_key(item), "{item}");
            let other = items_with(&keys, kind, change);
            let found = differences(&other, &plain);
            let want = Difference {
                item: item.to_owned(),
                enforced: true,
            };
            assert_eq!(found, [want]);
        }
        // The directory that is used without the key, written out.
        let written = items_with(&keys, kind, |c| {
            c.storage.volumes_dir = Some(c.volumes_dir());
        });
        assert_eq!(written, plain);
    }

    /// The items of a configuration whose first backend is of `kind`,
    /// after `change`.
    fn items_with(
        keys: &Keys,
        kind: openseat_types::config::BackendKind,
        change: impl Fn(&mut HubConfig),
    ) -> BTreeMap<String, String> {
        let mut config = config();
        config.backends[0].kind = kind;
        change(&mut config);
        fingerprints(&config, keys, None, "p")
    }

    fn enforced_names(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> Vec<String> {
        differences(a, b)
            .into_iter()
            .filter(|d| d.enforced)
            .map(|d| d.item)
            .collect()
    }

    #[test]
    fn the_id_range_of_a_systemd_backend_is_in_its_item() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        use openseat_types::config::BackendKind::Systemd;
        let one = items_with(&keys, Systemd, |c| c.isolation.uid_range = [61184, 65519]);
        let two = items_with(&keys, Systemd, |c| c.isolation.uid_range = [200000, 299999]);
        assert_eq!(enforced_names(&one, &two), vec!["backend.testing"]);
        // The range is not also in the rest of the configuration.
        assert_eq!(one["shown.configuration"], two["shown.configuration"]);
    }

    #[test]
    fn the_namespace_of_a_node_is_in_no_item() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        use openseat_types::config::BackendKind::Systemd;
        let none = items_with(&keys, Systemd, |_| {});
        let named = items_with(&keys, Systemd, |c| c.isolation.namespace = Some("t".into()));
        assert_eq!(none, named);
    }

    #[test]
    fn the_subordinate_id_ranges_of_a_podman_backend_are_in_its_item() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        use openseat_types::config::BackendKind::Podman;
        let ranges = |spaces: (u32, u32), builds: (u32, u32)| {
            items_with(&keys, Podman, move |c| {
                let podman = c.backends[0].podman.get_or_insert_with(Default::default);
                podman.space_uids = spaces;
                podman.build_uids = builds;
            })
        };
        let one = ranges((10000, 19999), (30000, 30999));
        let spaces = ranges((10000, 24999), (30000, 30999));
        let builds = ranges((10000, 19999), (40000, 40999));
        assert_eq!(enforced_names(&one, &spaces), vec!["backend.testing"]);
        assert_eq!(enforced_names(&one, &builds), vec!["backend.testing"]);
        assert!(enforced_names(&one, &ranges((10000, 19999), (30000, 30999))).is_empty());
    }

    /// The groups of volumes too, by what they are: a node that writes the
    /// default out, or whose release has no such key, is like the others.
    #[test]
    fn the_groups_of_volumes_of_a_podman_backend_are_in_its_item() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        use openseat_types::config::BackendKind::Podman;
        let groups = |range: Option<[u32; 2]>| {
            items_with(&keys, Podman, move |c| {
                let podman = c.backends[0].podman.get_or_insert_with(Default::default);
                podman.volume_gids = range;
            })
        };
        let default = groups(None);
        assert!(enforced_names(&default, &groups(Some([61_000, 61_999]))).is_empty());
        for other in [[61_000, 61_998], [62_000, 62_999]] {
            assert_eq!(
                enforced_names(&default, &groups(Some(other))),
                vec!["backend.testing"]
            );
        }
    }

    #[test]
    fn a_process_backend_has_no_id_range_in_any_item() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(dir.path()).unwrap();
        use openseat_types::config::BackendKind::Process;
        let one = items_with(&keys, Process, |c| c.isolation.uid_range = [61184, 65519]);
        let two = items_with(&keys, Process, |c| c.isolation.uid_range = [200000, 299999]);
        assert_eq!(
            one, two,
            "the range is the backend's alone, and a process backend has none"
        );
    }
}
