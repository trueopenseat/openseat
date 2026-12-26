//! Roles and the permission catalogue (design `roles.md`, §8).

use super::{Method, QueryBuilder, Route, path};
use crate::id::TokenId;
use crate::permissions::{Class, Kind, RoleKind, SEEDED};
use serde::{Deserialize, Serialize};

/// `GET /permissions`. `account.read`. Answers `200` with a page of
/// [`PermissionOut`] that holds them all, in the order of the catalogue.
pub const PERMISSIONS: Route = Route::new(Method::Get, "/api/v1/permissions");

/// `GET /roles`. `account.read`. Query [`RoleListQuery`]; answers `200` with
/// a page of [`Role`] that holds them all: the server roles, the space roles,
/// then the galaxy roles, each kind by name. `holders` is present for a caller
/// who holds `server.users.read`.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/roles");

/// `GET /roles/{kind}/{name}`. `account.read`. Answers `200` with [`Role`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/roles/{kind}/{name}");

/// `POST /roles`. `server.roles.manage`. Body [`CreateRole`]; answers `201`
/// with [`Role`].
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/roles");

/// `PATCH /roles/{kind}/{name}`. `server.roles.manage`. Takes `If-Match`
/// with the revision. Body [`UpdateRole`]; answers `200` with [`Role`].
pub const UPDATE: Route = Route::new(Method::Patch, "/api/v1/roles/{kind}/{name}").with_if_match();

/// `DELETE /roles/{kind}/{name}`. `server.roles.manage`. Query
/// [`DeleteRoleQuery`]; answers `200` with [`Moved`].
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/roles/{kind}/{name}");

/// The path of one role.
pub fn role_path(kind: RoleKind, name: &str) -> String {
    path(&GET, &[kind_word(kind), name])
}

/// The longest description of a role, in characters.
pub const MAX_ROLE_DESCRIPTION: usize = 200;

/// The longest name of a role, in bytes.
pub const MAX_ROLE_NAME: usize = 32;

/// A kind as an answer names it. A later release may have kinds that this
/// one does not know: a client reads such an answer instead of failing, and
/// keeps the word the server sent. A request takes the kind itself, so an
/// unknown word is refused there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Answered<K> {
    Known(K),
    /// The word of a kind this program does not know.
    Unknown(String),
}

impl<K> From<K> for Answered<K> {
    fn from(kind: K) -> Self {
        Answered::Known(kind)
    }
}

impl<K: Copy> Answered<K> {
    /// The kind, if this program knows it.
    pub fn known(&self) -> Option<K> {
        match self {
            Answered::Known(kind) => Some(*kind),
            Answered::Unknown(_) => None,
        }
    }
}

impl Answered<RoleKind> {
    /// The word as the server sent it.
    pub fn word(&self) -> &str {
        match self {
            Answered::Known(kind) => kind_word(*kind),
            Answered::Unknown(word) => word,
        }
    }
}

/// One line of the permission catalogue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOut {
    pub name: String,
    pub kind: Answered<Kind>,
    pub class: Class,
    pub description: String,
}

/// The most tokens that follow a role one answer or event lists. The counts
/// beside the lists are whole.
pub const MAX_LISTED_TOKENS: usize = 100;

/// A token that follows a role: it has an entry that names the role. A token
/// is no holder, so it never makes a role `role.in_use`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleFollower {
    pub id: TokenId,
    /// The name of the token's account.
    pub user: String,
    pub label: String,
}

/// How many accounts, groups, rules and spaces hold a role, how many members
/// of how many galaxies hold a galaxy role, and how many tokens follow it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleHolders {
    pub users: u64,
    pub groups: u64,
    pub rules: u64,
    pub spaces: u64,
    #[serde(default)]
    pub tokens: u64,
    /// Accounts and groups that hold a galaxy role, once for each galaxy.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub members: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub galaxies: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub kind: Answered<RoleKind>,
    pub name: String,
    /// The role's key: a seeded word or a UUID. It never changes.
    pub key: String,
    pub description: String,
    /// Sorted permission names; `["*"]` for a locked role.
    pub permissions: Vec<String>,
    /// A server role's reach: the name of a space role, or `*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<String>,
    /// The name of the space role a server role gives in every space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_space: Option<String>,
    /// The name of the space role a galaxy role gives in every space of the
    /// galaxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_role: Option<String>,
    pub locked: bool,
    pub seeded: bool,
    pub revision: i64,
    /// Only for a caller who holds `server.users.read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holders: Option<RoleHolders>,
    /// The tokens that follow the role, at most 100. Only on `GET
    /// /roles/{kind}/{name}`, for a caller who holds `server.tokens.manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followers: Option<Vec<RoleFollower>>,
}

/// The query of `GET /roles`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RoleKind>,
}

impl RoleListQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("kind", self.kind.map(kind_word).as_ref())
            .finish()
    }
}

/// The word of a kind of role, as paths and queries write it.
pub fn kind_word(kind: RoleKind) -> &'static str {
    match kind {
        RoleKind::Server => "server",
        RoleKind::Space => "space",
        RoleKind::Galaxy => "galaxy",
    }
}

/// The body of `POST /roles`. Names, not keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRole {
    pub kind: RoleKind,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub permissions: Vec<String>,
    /// A server role's reach. The space role `viewer` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_space: Option<String>,
    /// The space role a galaxy role gives in every space of the galaxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_role: Option<String>,
}

/// The body of `PATCH /roles/{kind}/{name}`: a field that is absent is kept.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRole {
    /// A new name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The whole new set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<String>,
    /// `null` clears the every-space role.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::clearable::deserialize"
    )]
    pub every_space: Option<Option<String>>,
    /// `null` clears the space role of a galaxy role.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::clearable::deserialize"
    )]
    pub space_role: Option<Option<String>>,
}

/// The query of `DELETE /roles/{kind}/{name}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRoleQuery {
    /// A role of the same kind that takes every account, group, rule and
    /// member of a galaxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_with: Option<String>,
}

impl DeleteRoleQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("replace_with", self.replace_with.as_ref())
            .finish()
    }
}

/// What a delete moved to the replacement, and the tokens it revoked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moved {
    pub users: u64,
    pub groups: u64,
    pub rules: u64,
    /// Members of galaxies, for a galaxy role.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub members: u64,
    /// At most 100 of the revoked tokens.
    #[serde(default)]
    pub revoked: Vec<RoleFollower>,
    #[serde(default)]
    pub revoked_count: u64,
}

/// Whether `name` may be the name of a role (AC-21). The error says the
/// rule that failed. The seeded words of all three kinds are refused here
/// too: a seeded role keeps its name.
pub fn check_role_name(name: &str) -> Result<(), &'static str> {
    const RULE: &str = "a role name has 1 to 32 lower-case letters, digits and `-`, starts with a letter and does not end with `-`";
    if name.is_empty() || name.len() > MAX_ROLE_NAME {
        return Err(RULE);
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() || bytes[bytes.len() - 1] == b'-' {
        return Err(RULE);
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(RULE);
    }
    if is_uuid_text(name) {
        return Err("a role name is not a UUID");
    }
    if matches!(name, "unknown" | "other") {
        return Err("`unknown` and `other` are reserved words");
    }
    if SEEDED.iter().any(|role| role.key == name) {
        return Err("the seeded role names are reserved");
    }
    Ok(())
}

/// Whether the text is a UUID in the short or the long form.
pub(super) fn is_uuid_text(text: &str) -> bool {
    let hex = |c: char| c.is_ascii_hexdigit();
    match text.len() {
        32 => text.chars().all(hex),
        36 => text.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => hex(c),
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use crate::permissions::{Class, Kind, RoleKind};
    use serde_json::json;

    #[test]
    fn role_names_follow_ac_21() {
        for ok in ["log-reader", "a", "a1-b2", &"x".repeat(32)] {
            assert!(check_role_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "Deployer",
            "-x",
            "x-",
            "",
            &"x".repeat(33),
            "unknown",
            "other",
            "*",
            "owner",
            "admin",
            "viewer",
            "publisher",
            "collaborator",
            "member",
            "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62",
            "log reader",
            "lög",
            "1abc",
        ] {
            assert!(check_role_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_role_and_its_bodies_round_trip() {
        // A locked server role: every permission, reach "*", every space
        // "owner", and no holders field.
        round_trip(
            &Role {
                kind: RoleKind::Server.into(),
                name: "admin".into(),
                key: "admin".into(),
                description: "Everything.".into(),
                permissions: vec!["*".into()],
                reach: Some("*".into()),
                every_space: Some("owner".into()),
                space_role: None,
                locked: true,
                seeded: true,
                revision: 1,
                holders: None,
                followers: None,
            },
            json!({
                "kind": "server", "name": "admin", "key": "admin",
                "description": "Everything.", "permissions": ["*"],
                "reach": "*", "every_space": "owner",
                "locked": true, "seeded": true, "revision": 1
            }),
        );
        round_trip(
            &Role {
                kind: RoleKind::Space.into(),
                name: "log-reader".into(),
                key: "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62".into(),
                description: String::new(),
                permissions: vec!["space.logs.read".into(), "space.open".into()],
                reach: None,
                every_space: None,
                space_role: None,
                locked: false,
                seeded: false,
                revision: 4,
                holders: Some(RoleHolders {
                    users: 1,
                    groups: 2,
                    rules: 3,
                    spaces: 2,
                    tokens: 0,
                    members: 0,
                    galaxies: 0,
                }),
                followers: None,
            },
            json!({
                "kind": "space", "name": "log-reader",
                "key": "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62",
                "description": "", "permissions": ["space.logs.read", "space.open"],
                "locked": false, "seeded": false, "revision": 4,
                "holders": {"users": 1, "groups": 2, "rules": 3, "spaces": 2, "tokens": 0}
            }),
        );
        // A galaxy role: no reach, and a space role.
        round_trip(
            &Role {
                kind: RoleKind::Galaxy.into(),
                name: "member".into(),
                key: "member".into(),
                description: String::new(),
                permissions: vec!["galaxy.open".into()],
                reach: None,
                every_space: None,
                space_role: Some("viewer".into()),
                locked: false,
                seeded: true,
                revision: 1,
                holders: Some(RoleHolders {
                    members: 3,
                    galaxies: 2,
                    ..RoleHolders::default()
                }),
                followers: None,
            },
            json!({
                "kind": "galaxy", "name": "member", "key": "member",
                "description": "", "permissions": ["galaxy.open"],
                "space_role": "viewer",
                "locked": false, "seeded": true, "revision": 1,
                "holders": {
                    "users": 0, "groups": 0, "rules": 0, "spaces": 0, "tokens": 0,
                    "members": 3, "galaxies": 2
                }
            }),
        );
        let create = json!({
            "kind": "server", "name": "auditor", "permissions": [], "reach": "viewer"
        });
        let body: CreateRole = serde_json::from_value(create.clone()).unwrap();
        assert_eq!(body.description, "");
        assert_eq!((body.every_space, body.space_role), (None, None));
        refuses_unknown::<CreateRole>(create);
        // `{}` keeps every field; `null` clears the every-space role.
        let keeps: UpdateRole = serde_json::from_value(json!({})).unwrap();
        assert_eq!(keeps, UpdateRole::default());
        let clears: UpdateRole = serde_json::from_value(json!({"every_space": null})).unwrap();
        assert_eq!(clears.every_space, Some(None));
        let sets: UpdateRole = serde_json::from_value(json!({"every_space": "viewer"})).unwrap();
        assert_eq!(sets.every_space, Some(Some("viewer".into())));
        assert_eq!(serde_json::to_value(&keeps).unwrap(), json!({}));
        let clears_role: UpdateRole = serde_json::from_value(json!({"space_role": null})).unwrap();
        assert_eq!(clears_role.space_role, Some(None));
        assert_eq!(
            serde_json::to_value(&clears).unwrap(),
            json!({"every_space": null})
        );
        refuses_unknown::<UpdateRole>(json!({}));
    }

    /// The next kind does not break a client of this release, and its word
    /// is kept. A request still names a kind this release knows.
    #[test]
    fn a_kind_of_a_later_release_is_read_and_kept() {
        let line = json!({
            "name": "orbit.open", "kind": "orbit", "class": "read", "description": ""
        });
        let read: PermissionOut = serde_json::from_value(line.clone()).unwrap();
        assert_eq!(read.kind, Answered::Unknown("orbit".into()));
        assert_eq!(read.kind.known(), None);
        assert_eq!(serde_json::to_value(&read).unwrap(), line);
        let role = json!({
            "kind": "orbit", "name": "pilot", "key": "pilot", "description": "",
            "permissions": ["orbit.open"], "locked": false, "seeded": true, "revision": 1
        });
        let read: Role = serde_json::from_value(role.clone()).unwrap();
        assert_eq!((read.kind.known(), read.kind.word()), (None, "orbit"));
        assert_eq!(serde_json::to_value(&read).unwrap(), role);
        assert_eq!(
            Answered::from(RoleKind::Galaxy).known(),
            Some(RoleKind::Galaxy)
        );
        let asked = json!({"kind": "orbit", "name": "pilot", "permissions": []});
        assert!(serde_json::from_value::<CreateRole>(asked).is_err());
        assert!(serde_json::from_value::<RoleListQuery>(json!({"kind": "orbit"})).is_err());
    }

    #[test]
    fn the_catalogue_entry_and_the_paths_are_as_written() {
        round_trip(
            &PermissionOut {
                name: "space.open".into(),
                kind: Kind::Space.into(),
                class: Class::Read,
                description: "Open the space.".into(),
            },
            json!({
                "name": "space.open", "kind": "space", "class": "read",
                "description": "Open the space."
            }),
        );
        assert_eq!(
            role_path(RoleKind::Space, "log-reader"),
            "/api/v1/roles/space/log-reader"
        );
        assert_eq!(
            role_path(RoleKind::Server, "a b"),
            "/api/v1/roles/server/a%20b"
        );
        assert_eq!(PERMISSIONS.path, "/api/v1/permissions");
        const { assert!(UPDATE.if_match) };
        const { assert!(!DELETE.if_match) };
    }
}
