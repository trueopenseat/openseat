//! What must be alike between the nodes of a cluster (stage 5, §6, piece
//! 5.2b3).
//!
//! Each member records a fingerprint of each item: a hash of the value, and
//! for a key a hash of the key with a fixed label. The fingerprint of a
//! value that is not a key is not secret. A joining node compares its
//! fingerprints with those of the active member that has been one longest.
//! A difference in an enforced item keeps it `joining`, with
//! `node.mismatch` naming the item. An item whose name begins with
//! [`SHOWN`] is only reported: `openseat admin nodes` shows each
//! difference.

use crate::mounts::MountFacts;
use openseat_secrets::Keys;
use openseat_types::config::HubConfig;
use serde::Serialize;
use sha2::{Digest, Sha256};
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

fn hash(label: &str, value: &str) -> String {
    let mut sha = Sha256::new();
    sha.update(b"openseat likeness\0");
    sha.update(label.as_bytes());
    sha.update([0u8]);
    sha.update(value.as_bytes());
    sha.finalize().iter().map(|b| format!("{b:02x}")).collect()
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
    let mut put = |item: &str, value: String| {
        found.insert(item.to_owned(), hash(item, &value));
    };
    put("platform", platform.to_owned());
    put(
        "data_dir",
        config.server.data_dir.to_string_lossy().into_owned(),
    );
    put("content.mode", json(&config.content.mode));
    put("content.domain", json(&config.content.domain));
    put("content.host", json(&config.content.host));
    put("server.hub_host", config.server.hub_host.clone());
    put("cluster.node_timeout", json(&config.cluster.node_timeout));
    put("cluster.run_grace", json(&config.cluster.run_grace));
    // The kind of the shared file system, and for NFS its major version.
    let (kind, major) = match mount {
        Some(mount) => (format!("{:?}", mount.kind), mount.nfs_major),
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
    found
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

#[cfg(test)]
mod tests {
    use super::*;

    fn map(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(k, v)| ((*k).to_owned(), hash(k, v)))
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
        }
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
        assert_eq!(names(&strange, &local), vec!["secret_key", "signing_key"]);
        assert!(
            fingerprints(&config, &Keys::load(dir.path()).unwrap(), None, "p") == local,
            "the same keys and values give the same fingerprints"
        );
    }

    #[test]
    fn the_fingerprint_does_not_show_the_value() {
        let one = map(&[("data_dir", "/srv/secret-place")]);
        assert!(!one["data_dir"].contains("secret"));
        assert_eq!(one["data_dir"].len(), 64);
    }
}
