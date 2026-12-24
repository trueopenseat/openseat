//! Galaxies: what owns a space, as the API names it (galaxies, GX-5).

use serde::{Deserialize, Serialize};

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
    fn a_galaxy_is_shown_as_an_owner_with_its_prefix() {
        assert_eq!(owner_text("analytics"), "galaxy:analytics");
    }
}
