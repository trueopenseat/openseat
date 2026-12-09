//! Identifiers.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

/// A text that is not a valid identifier of the kind asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidId(pub String);

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidId {}

macro_rules! uuid_id {
    ($( $(#[$doc:meta])* $name:ident; )*) => { $(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// A new id. Ids are UUIDv7 values, so they sort by creation time.
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.as_hyphenated().fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;
            fn from_str(s: &str) -> Result<Self, InvalidId> {
                // Only the canonical form, so that one id has one text.
                match Uuid::try_parse(s) {
                    Ok(u) if s.len() == 36 && !s.bytes().any(|b| b.is_ascii_uppercase()) => {
                        Ok(Self(u))
                    }
                    _ => Err(InvalidId(format!(
                        "`{s}` is not a valid {}", stringify!($name)
                    ))),
                }
            }
        }
    )* };
}

uuid_id! {
    UserId;
    GroupId;
    TokenId;
    SessionId;
    ContentSessionId;
    SpaceId;
    BundleId;
    DeploymentId;
    ChangeId;
    VersionId;
    EnvironmentId;
    BuildId;
    EventId;
    RunId;
    OutputId;
    AddressId;
    IntegrationId;
    ConnectionId;
    GrantId;
    MailId;
    /// A foreign bundle a space holds (stage 3b).
    ForeignBundleId;
    /// A rebuild of spaces (stage 4).
    RebuildId;
}

impl EventId {
    /// The id of the one event that says the deployment `deployment`
    /// ended, for an end at `ended_at` milliseconds (stage 5, C125(2)).
    /// Whoever writes that event gives it this id, so that the event
    /// is stored once however often and by however many nodes it is
    /// written, and any node can ask whether it is stored. The id
    /// sorts where the end was, not where the event was written.
    pub fn of_end(deployment: DeploymentId, ended_at: i64) -> EventId {
        let at = u64::try_from(ended_at).unwrap_or(0).to_be_bytes();
        let mut bytes = *deployment.as_uuid().as_bytes();
        // The first 48 bits of a UUIDv7 are its time in milliseconds.
        bytes[..6].copy_from_slice(&at[2..]);
        EventId(Uuid::from_bytes(bytes))
    }

    /// The id that sorts directly after this one: every id that is not
    /// after this one is before it.
    pub fn next(self) -> EventId {
        EventId(Uuid::from_u128(self.0.as_u128().saturating_add(1)))
    }
}

const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// An instance id: 12 lower-case base-32 characters, short enough for unit
/// names and socket paths.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstanceId(String);

impl InstanceId {
    pub const LEN: usize = 12;

    /// A new random id, from 60 random bits.
    pub fn new() -> Self {
        let mut bits = Uuid::new_v4().as_u128();
        let mut text = String::with_capacity(Self::LEN);
        for _ in 0..Self::LEN {
            text.push(BASE32[(bits & 31) as usize] as char);
            bits >>= 5;
        }
        Self(text)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for InstanceId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for InstanceId {
    type Err = InvalidId;

    fn from_str(s: &str) -> Result<Self, InvalidId> {
        if s.len() == Self::LEN && s.bytes().all(|b| BASE32.contains(&b)) {
            Ok(Self(s.to_owned()))
        } else {
            Err(InvalidId(format!("`{s}` is not a valid instance id")))
        }
    }
}

/// Names that no space may take.
pub const RESERVED_SPACE_NAMES: &[&str] = &["www", "api", "admin", "hub", "s"];

/// A space name: a DNS label of lower-case letters, digits and hyphens, at
/// most 63 characters, starting with a letter.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SpaceName(String);

impl SpaceName {
    pub const MAX_LEN: usize = 63;

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the name is on the built-in reserved list. The operator's
    /// additions are checked by the server.
    pub fn is_reserved(&self) -> bool {
        RESERVED_SPACE_NAMES.contains(&self.0.as_str())
    }

    /// Whether the name has `--` as its third and fourth characters, as
    /// `xn--` names have: the form in which host names carry characters
    /// outside ASCII. A browser may show such a label as other
    /// characters, so one could pass for another name. No new space and
    /// no alias takes such a name. A space that has one keeps it: the
    /// name still parses.
    pub fn has_encoded_form(&self) -> bool {
        self.0.as_bytes().get(2..4) == Some(b"--")
    }
}

impl fmt::Display for SpaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SpaceName {
    type Err = InvalidId;

    fn from_str(s: &str) -> Result<Self, InvalidId> {
        let bad = |why: &str| InvalidId(format!("`{s}` is not a valid space name: {why}"));
        if s.is_empty() {
            return Err(bad("it is empty"));
        }
        if s.len() > Self::MAX_LEN {
            return Err(bad("it is longer than 63 characters"));
        }
        if !s.as_bytes()[0].is_ascii_lowercase() {
            return Err(bad("it must start with a lower-case letter"));
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(bad(
                "only lower-case letters, digits and hyphens are allowed",
            ));
        }
        // A host name label may not end with a hyphen.
        if s.ends_with('-') {
            return Err(bad("it may not end with a hyphen"));
        }
        Ok(Self(s.to_owned()))
    }
}

macro_rules! serde_as_text {
    ($ty:ty) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let text = String::deserialize(d)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

serde_as_text!(InstanceId);
serde_as_text!(SpaceName);

/// A member's id: new at every start of a node (stage 5). It is what
/// every `node_id` column of the database holds, and a lease's holder.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub String);

impl NodeId {
    /// A new id. Ids sort by creation time.
    pub fn new() -> NodeId {
        NodeId(Uuid::now_v7().as_hyphenated().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for NodeId {
    fn default() -> NodeId {
        NodeId::new()
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn uuid_ids_are_version_7_and_round_trip() {
        let id = SpaceId::new();
        assert_eq!(id.as_uuid().get_version_num(), 7);
        let text = id.to_string();
        assert_eq!(text.parse::<SpaceId>(), Ok(id));
        assert_eq!(serde_json::to_string(&id).unwrap(), format!("\"{text}\""));
    }

    #[test]
    fn only_the_canonical_text_of_an_id_is_accepted() {
        let id = UserId::new().to_string();
        assert!(id.to_uppercase().parse::<UserId>().is_err());
        assert!(id.replace('-', "").parse::<UserId>().is_err());
        assert!(format!("{{{id}}}").parse::<UserId>().is_err());
        assert!("".parse::<UserId>().is_err());
    }

    #[test]
    fn later_ids_sort_after_earlier_ones() {
        let first = EventId::new();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(EventId::new() > first);
    }

    #[test]
    fn the_id_of_a_deployment_s_end_is_the_same_for_every_writer_and_sorts_at_the_end_s_time() {
        let deployment = DeploymentId::new();
        let other = DeploymentId::new();
        let at = 1_600_000_000_000_i64;
        let id = EventId::of_end(deployment, at);
        assert_eq!(id, EventId::of_end(deployment, at));
        assert_ne!(id, EventId::of_end(other, at));
        assert_ne!(id, EventId::of_end(deployment, at + 1));
        // Its text is canonical and of version 7, as every id's.
        assert_eq!(id.to_string().parse::<EventId>().unwrap(), id);
        assert_eq!(id.as_uuid().get_version_num(), 7);
        // It sorts by the time of the end, as text too.
        assert!(EventId::of_end(deployment, at - 1) < id);
        assert!(EventId::of_end(other, at - 1).to_string() < id.to_string());
        assert!(id < EventId::new(), "an end in the year 2020");
        // The id after it: nothing is between the two.
        assert!(id < id.next());
        assert_eq!(id.next().as_uuid().as_u128(), id.as_uuid().as_u128() + 1);
        assert!(id.to_string() < id.next().to_string());
    }

    #[test]
    fn instance_ids_have_the_fixed_form() {
        let mut seen = HashSet::new();
        for _ in 0..1000 {
            let id = InstanceId::new();
            assert_eq!(id.as_str().len(), 12);
            assert_eq!(id.as_str().parse::<InstanceId>(), Ok(id.clone()));
            assert!(seen.insert(id));
        }
        for text in [
            "",
            "abc",
            "ABCDEFGHIJKL",
            "abcdefghijk1",
            "abcdefghijklm",
            "../../../etc",
        ] {
            assert!(text.parse::<InstanceId>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_socket_path_fits_the_limit() {
        let path = format!("/run/openseat/i/{}/s", InstanceId::new());
        assert_eq!(path.len(), 30); // 31 bytes with the terminating NUL
        assert!(path.len() < 107);
    }

    #[test]
    fn space_names_are_dns_labels() {
        for ok in ["a", "sales-dashboard", "x1", &"a".repeat(63)] {
            assert!(ok.parse::<SpaceName>().is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            "1abc",
            "-abc",
            "abc-",
            "Sales",
            "a_b",
            "a.b",
            "a b",
            "żółć",
            "a/b",
            &"a".repeat(64),
        ] {
            assert!(bad.parse::<SpaceName>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_name_with_two_hyphens_in_third_place_parses_and_is_marked() {
        for name in ["xn--80ak6aa92e", "ab--c", "zz--", "a1--b-c"] {
            match name.parse::<SpaceName>() {
                Ok(parsed) => assert!(parsed.has_encoded_form(), "{name}"),
                // `zz--` ends with a hyphen, which no name may.
                Err(_) => assert!(name.ends_with('-'), "{name}"),
            }
        }
        for name in ["a--b", "abc--d", "ab-c-d", "a-b", "abc", "ab"] {
            assert!(
                !name.parse::<SpaceName>().unwrap().has_encoded_form(),
                "{name}"
            );
        }
    }

    #[test]
    fn reserved_names_are_recognised() {
        assert!("admin".parse::<SpaceName>().unwrap().is_reserved());
        assert!(!"sales".parse::<SpaceName>().unwrap().is_reserved());
    }
}
