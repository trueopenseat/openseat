//! Galaxies: what owns a space, as the API names it (galaxies, GX-5), the
//! names of galaxies and volumes, and what a galaxy's row holds as JSON.

use crate::id::{InvalidId, RESERVED_SPACE_NAMES, serde_as_text};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// What kind of principal owns a space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerKind {
    /// An account: a personal space. Also what an answer without the field
    /// means, from an older Hub.
    #[default]
    User,
    Galaxy,
    /// A kind this release does not know: one that a newer release wrote.
    /// Sent as `unknown` for a space whose owner is of such a kind.
    #[serde(other)]
    Unknown,
}

/// What the owner of a galaxy's space begins with, where an account's name
/// stands for a personal space.
pub const OWNER_PREFIX: &str = "galaxy:";

/// What the API shows as the owner of a galaxy's space: `galaxy:<name>`.
pub fn owner_text(galaxy: &str) -> String {
    format!("{OWNER_PREFIX}{galaxy}")
}

/// The longest title of a galaxy, in characters.
pub const MAX_GALAXY_TITLE: usize = 100;

/// The longest description of a galaxy, in characters.
pub const MAX_GALAXY_DESCRIPTION: usize = 1000;

/// The most members of a galaxy (GX-68).
pub const MAX_GALAXY_MEMBERS: u32 = 1000;

/// The most volumes a galaxy may have, whatever its bound (GX-68).
pub const MAX_GALAXY_VOLUMES: u32 = 100;

/// The most volumes a space may mount (GX-24).
pub const MAX_SPACE_MOUNTS: usize = 8;

/// What a galaxy's name looks like, for the message of a refusal.
pub(crate) const GALAXY_NAME_RULE: &str = "it has 3 to 40 lower-case letters, digits and \
    single hyphens, starts with a letter and does not end with a hyphen";

/// Whether a text has the form of a galaxy's name (GX-1). Whether the name is
/// reserved is not asked.
pub(crate) fn check_galaxy_name(name: &str) -> Result<(), &'static str> {
    let bytes = name.as_bytes();
    let good = (GalaxyName::MIN_LEN..=GalaxyName::MAX_LEN).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[bytes.len() - 1] != b'-'
        && !name.contains("--")
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
    if good { Ok(()) } else { Err(GALAXY_NAME_RULE) }
}

/// The name of a galaxy (GX-1): 3 to 40 lower-case letters, digits and single
/// hyphens, starting with a letter and not ending with a hyphen. Only the form:
/// whether the name is reserved is [`GalaxyName::is_reserved`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GalaxyName(String);

impl GalaxyName {
    pub const MIN_LEN: usize = 3;
    pub const MAX_LEN: usize = 40;

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the name is on the built-in reserved list, that of the names
    /// of spaces. No new galaxy takes such a name. The operator's
    /// `galaxies.reserved_names` are checked by the server.
    pub fn is_reserved(&self) -> bool {
        RESERVED_SPACE_NAMES.contains(&self.0.as_str())
    }
}

impl fmt::Display for GalaxyName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for GalaxyName {
    type Err = InvalidId;

    fn from_str(s: &str) -> Result<Self, InvalidId> {
        check_galaxy_name(s)
            .map_err(|why| InvalidId(format!("`{s}` is not a valid galaxy name: {why}")))?;
        Ok(Self(s.to_owned()))
    }
}

serde_as_text!(GalaxyName);

/// What the label of every address of a galaxy's space begins with in part B:
/// `<galaxy>--`. No space's name and no alias may begin with it once the
/// galaxy exists (GX-77).
pub fn reserved_prefix(name: &GalaxyName) -> String {
    format!("{name}--")
}

/// The name of a volume, unique in its galaxy (GX-23): a DNS label, so 1 to
/// 63 lower-case letters, digits and hyphens that neither starts nor ends
/// with a hyphen.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VolumeName(String);

impl VolumeName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VolumeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for VolumeName {
    type Err = InvalidId;

    fn from_str(s: &str) -> Result<Self, InvalidId> {
        if crate::config::is_dns_label(s) {
            Ok(Self(s.to_owned()))
        } else {
            Err(InvalidId(format!(
                "`{s}` is not a valid volume name: it has 1 to 63 lower-case letters, digits \
                 and hyphens, and neither starts nor ends with a hyphen"
            )))
        }
    }
}

serde_as_text!(VolumeName);

/// What a galaxy may have at most (GX-49).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GalaxyBounds {
    pub max_spaces: u32,
    /// At most [`MAX_GALAXY_VOLUMES`].
    pub max_volumes: u32,
    /// The most that the quotas of its volumes may add up to, in bytes.
    pub volume_quota: u64,
    /// The keys that a newer release wrote, kept as they are.
    #[serde(flatten)]
    pub later: BTreeMap<String, serde_json::Value>,
}

impl Default for GalaxyBounds {
    fn default() -> Self {
        Self {
            max_spaces: 100,
            max_volumes: 10,
            volume_quota: 0,
            later: BTreeMap::new(),
        }
    }
}

/// The settings of a galaxy. This release has none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GalaxySettings {
    /// The keys that a newer release wrote, kept as they are.
    #[serde(flatten)]
    pub later: BTreeMap<String, serde_json::Value>,
}

/// The answer to whatever names or asks about galaxies on a Hub that has them
/// turned off (GX-78). It is one text, so that it says nothing of a name.
pub fn turned_off() -> crate::Error {
    crate::Error::new(
        crate::ErrorCode::GalaxyTurnedOff,
        "Galaxies are turned off on this Hub. An operator turns them on with `galaxies.enabled`.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_kind_of_owner_reads_as_unknown() {
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            owner_kind: OwnerKind,
        }
        let read = |text: &str| serde_json::from_str::<Answer>(text).unwrap().owner_kind;
        assert_eq!(read(r#"{"owner_kind": "steward"}"#), OwnerKind::Unknown);
        assert_eq!(read(r#"{"owner_kind": "user"}"#), OwnerKind::User);
        assert_eq!(read(r#"{"owner_kind": "galaxy"}"#), OwnerKind::Galaxy);
        assert_eq!(read("{}"), OwnerKind::User);
        assert_eq!(
            serde_json::to_string(&[OwnerKind::User, OwnerKind::Galaxy]).unwrap(),
            r#"["user","galaxy"]"#
        );
    }

    #[test]
    fn a_galaxy_name_is_what_gx_1_says() {
        let forty = format!("a{}", "b".repeat(39));
        for ok in ["abc", "a-b", "a-b-c", "team2", forty.as_str()] {
            let name: GalaxyName = ok.parse().unwrap();
            assert_eq!((name.as_str(), name.to_string().as_str()), (ok, ok));
            assert_eq!(serde_json::to_string(&name).unwrap(), format!("\"{ok}\""));
        }
        let long = format!("{forty}b");
        for bad in [
            "ab",
            long.as_str(),
            "a--b",
            "xn--abc",
            "-ab",
            "ab-",
            "1ab",
            "Abc",
            "aBc",
            "a_b",
            "a.b",
            "a b",
            "abc\n",
            "\u{e4}bc",
            "a\u{301}b",
            "",
        ] {
            assert!(bad.parse::<GalaxyName>().is_err(), "{bad:?}");
            assert!(
                serde_json::from_value::<GalaxyName>(bad.into()).is_err(),
                "{bad:?}"
            );
        }
    }

    /// As a space's name: the form parses, and who makes one asks.
    #[test]
    fn a_reserved_galaxy_name_parses_and_says_so() {
        for name in ["www", "api", "admin", "hub"] {
            assert!(name.parse::<GalaxyName>().unwrap().is_reserved(), "{name}");
        }
        for name in ["analytics", "hub2", "www-team"] {
            assert!(!name.parse::<GalaxyName>().unwrap().is_reserved(), "{name}");
        }
    }

    #[test]
    fn a_volume_name_is_a_dns_label() {
        let longest = "v".repeat(63);
        for ok in ["shared", "a", "7", "a-b", "a--b", longest.as_str()] {
            assert_eq!(ok.parse::<VolumeName>().unwrap().as_str(), ok);
        }
        let long = "v".repeat(64);
        for bad in [
            "",
            "-a",
            "a-",
            "A",
            "a_b",
            "a.b",
            "a/b",
            "..",
            "a\n",
            long.as_str(),
        ] {
            assert!(bad.parse::<VolumeName>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_galaxy_reserves_the_start_of_its_spaces_labels() {
        assert_eq!(
            reserved_prefix(&"analytics".parse().unwrap()),
            "analytics--"
        );
        // Both ways are plain: no galaxy's name holds the `--`, so one
        // galaxy's prefix never begins another's.
        assert!("analytics--x".parse::<GalaxyName>().is_err());
    }

    #[test]
    fn bounds_and_settings_keep_what_a_newer_release_wrote() {
        let text = r#"{"max_spaces":5,"max_volumes":3,"volume_quota":7,"max_calls":{"a":[1]}}"#;
        let bounds: GalaxyBounds = serde_json::from_str(text).unwrap();
        assert_eq!(
            (bounds.max_spaces, bounds.max_volumes, bounds.volume_quota),
            (5, 3, 7)
        );
        assert_eq!(serde_json::to_string(&bounds).unwrap(), text);
        // A key that is not there has its default; the others stay.
        let bounds: GalaxyBounds =
            serde_json::from_str(r#"{"max_spaces":5,"max_calls":3}"#).unwrap();
        assert_eq!(
            (bounds.max_spaces, bounds.max_volumes, bounds.volume_quota),
            (5, 10, 0)
        );
        assert_eq!(bounds.later["max_calls"], 3);
        let big = GalaxyBounds {
            volume_quota: u64::MAX,
            ..GalaxyBounds::default()
        };
        let again: GalaxyBounds =
            serde_json::from_str(&serde_json::to_string(&big).unwrap()).unwrap();
        assert_eq!(again, big);
        // A key of this release with a wrong value is an error, not a later key.
        assert!(serde_json::from_str::<GalaxyBounds>(r#"{"max_spaces":"5"}"#).is_err());

        let text = r#"{"inherit":["A"]}"#;
        let settings: GalaxySettings = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&settings).unwrap(), text);
        assert_eq!(
            serde_json::to_string(&GalaxySettings::default()).unwrap(),
            "{}"
        );
    }

    #[test]
    fn a_new_galaxys_bounds_are_the_same_in_the_code_and_the_configuration() {
        let code = GalaxyBounds::default();
        let file = crate::config::DefaultBounds::default();
        assert_eq!(
            (code.max_spaces, code.max_volumes, code.volume_quota),
            (
                file.max_spaces,
                file.max_volumes,
                file.volume_quota.as_bytes()
            )
        );
    }

    #[test]
    fn a_galaxy_is_shown_as_an_owner_with_its_prefix() {
        assert_eq!(owner_text("analytics"), "galaxy:analytics");
    }
}
