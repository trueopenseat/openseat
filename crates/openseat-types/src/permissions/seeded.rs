//! The six roles of today, as permission sets (design `roles.md`, §2).

use super::{Kind, Perm, PermSet};

/// Whether a role is for the server or for a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RoleKind {
    Server,
    Space,
}

/// The space permissions a server role may use. `All` is `*`; `Role` names
/// a seeded space role by its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    All,
    Role(&'static str),
}

/// A role the release creates itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeededRole {
    pub kind: RoleKind,
    pub key: &'static str,
    pub perms: PermSet,
    /// For a server role only.
    pub reach: Option<Reach>,
    /// The space role a server role gives in every space. For a server role
    /// only.
    pub every_space: Option<&'static str>,
    pub locked: bool,
}

const SPACE_VIEWER: PermSet = PermSet::of(&[Perm::SpaceOpen, Perm::SpaceRunsRead]);

const SPACE_COLLABORATOR: PermSet = SPACE_VIEWER.union(PermSet::of(&[
    Perm::SpaceLogsRead,
    Perm::SpaceDeploymentsRead,
    Perm::SpaceSettingsRead,
    Perm::SpaceOutputsRead,
    Perm::SpaceDeploy,
    Perm::SpaceSettingsEdit,
    Perm::SpaceScheduleEdit,
    Perm::SpaceSecretsEdit,
    Perm::SpaceRunsStart,
]));

/// The six seeded roles, server roles first.
pub const SEEDED: [SeededRole; 6] = [
    SeededRole {
        kind: RoleKind::Server,
        key: "viewer",
        perms: PermSet::EMPTY,
        reach: Some(Reach::Role("viewer")),
        every_space: None,
        locked: false,
    },
    SeededRole {
        kind: RoleKind::Server,
        key: "publisher",
        perms: PermSet::of(&[Perm::ServerSpacesCreate]),
        reach: Some(Reach::All),
        every_space: None,
        locked: false,
    },
    SeededRole {
        kind: RoleKind::Server,
        key: "admin",
        perms: PermSet::kind(Kind::Server),
        reach: Some(Reach::All),
        every_space: Some("owner"),
        locked: true,
    },
    SeededRole {
        kind: RoleKind::Space,
        key: "viewer",
        perms: SPACE_VIEWER,
        reach: None,
        every_space: None,
        locked: false,
    },
    SeededRole {
        kind: RoleKind::Space,
        key: "collaborator",
        perms: SPACE_COLLABORATOR,
        reach: None,
        every_space: None,
        locked: false,
    },
    SeededRole {
        kind: RoleKind::Space,
        key: "owner",
        perms: PermSet::kind(Kind::Space),
        reach: None,
        every_space: None,
        locked: true,
    },
];

/// The seeded role of `kind` with this key, if there is one.
pub fn seeded(kind: RoleKind, key: &str) -> Option<&'static SeededRole> {
    SEEDED.iter().find(|r| r.kind == kind && r.key == key)
}

impl SeededRole {
    /// The space permissions the role may use.
    pub fn reach_set(&self) -> PermSet {
        match self.reach {
            Some(Reach::All) => PermSet::kind(Kind::Space),
            Some(Reach::Role(key)) => {
                seeded(RoleKind::Space, key).map_or(PermSet::EMPTY, |r| r.perms)
            }
            None => PermSet::EMPTY,
        }
    }

    /// The space permissions the role gives in every space.
    pub fn every_space_set(&self) -> PermSet {
        self.every_space
            .and_then(|key| seeded(RoleKind::Space, key))
            .map_or(PermSet::EMPTY, |r| r.perms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::CATALOGUE;

    #[test]
    fn the_seeded_roles_are_the_six_of_section_2() {
        use Perm::*;
        let viewer = PermSet::of(&[SpaceOpen, SpaceRunsRead]);
        let collaborator = viewer
            | PermSet::of(&[
                SpaceLogsRead,
                SpaceDeploymentsRead,
                SpaceSettingsRead,
                SpaceOutputsRead,
                SpaceDeploy,
                SpaceSettingsEdit,
                SpaceScheduleEdit,
                SpaceSecretsEdit,
                SpaceRunsStart,
            ]);
        let s = |kind, key| *seeded(kind, key).unwrap();
        assert_eq!(
            s(RoleKind::Server, "viewer"),
            SeededRole {
                kind: RoleKind::Server,
                key: "viewer",
                perms: PermSet::EMPTY,
                reach: Some(Reach::Role("viewer")),
                every_space: None,
                locked: false
            }
        );
        assert_eq!(
            s(RoleKind::Server, "publisher").perms,
            PermSet::of(&[ServerSpacesCreate])
        );
        assert_eq!(s(RoleKind::Server, "publisher").reach, Some(Reach::All));
        let admin = s(RoleKind::Server, "admin");
        assert_eq!(
            (admin.perms, admin.reach, admin.every_space, admin.locked),
            (
                PermSet::kind(Kind::Server),
                Some(Reach::All),
                Some("owner"),
                true
            )
        );
        assert_eq!(s(RoleKind::Space, "viewer").perms, viewer);
        assert_eq!(s(RoleKind::Space, "collaborator").perms, collaborator);
        assert_eq!(
            (
                s(RoleKind::Space, "owner").perms,
                s(RoleKind::Space, "owner").locked
            ),
            (PermSet::kind(Kind::Space), true)
        );
        assert_eq!(SEEDED.len(), 6);
        assert!(
            seeded(RoleKind::Space, "admin").is_none()
                && seeded(RoleKind::Server, "owner").is_none()
        );
    }

    #[test]
    fn the_seeded_roles_keep_the_rules_of_the_design() {
        let reserved: PermSet = CATALOGUE
            .iter()
            .filter(|e| e.reserved)
            .map(|e| e.perm)
            .collect();
        for role in &SEEDED {
            // AC-10: every seeded space role holds `space.open`.
            if role.kind == RoleKind::Space {
                assert!(role.perms.contains(Perm::SpaceOpen), "{}", role.key);
                assert!(
                    role.perms
                        .is_superset(role.perms & PermSet::kind(Kind::Space))
                );
                assert_eq!(role.perms & PermSet::kind(Kind::Space), role.perms);
                assert!(role.reach.is_none() && role.every_space.is_none());
            } else {
                // Kinds: a server role holds server permissions only.
                assert_eq!(role.perms & PermSet::kind(Kind::Server), role.perms);
                assert!(role.reach.is_some());
                // AC-47: whoever may create spaces reaches all of them, or is an owner.
                if role.perms.contains(Perm::ServerSpacesCreate) {
                    assert!(
                        role.reach == Some(Reach::All) || role.every_space == Some("owner"),
                        "{}",
                        role.key
                    );
                }
            }
            // AC-3: no role but `admin` holds a reserved permission.
            if !(role.kind == RoleKind::Server && role.key == "admin") {
                assert!((role.perms & reserved).is_empty(), "{}", role.key);
            }
            if role.locked {
                let whole = match role.kind {
                    RoleKind::Server => Kind::Server,
                    RoleKind::Space => Kind::Space,
                };
                assert_eq!(role.perms, PermSet::kind(whole));
            }
        }
        let space = |key| seeded(RoleKind::Space, key).unwrap().perms;
        let server = |key| *seeded(RoleKind::Server, key).unwrap();
        assert_eq!(server("viewer").reach_set(), space("viewer"));
        assert_eq!(server("publisher").reach_set(), PermSet::kind(Kind::Space));
        assert_eq!(server("admin").reach_set(), PermSet::kind(Kind::Space));
        assert_eq!(server("admin").every_space_set(), space("owner"));
        assert_eq!(server("viewer").every_space_set(), PermSet::EMPTY);
        assert_eq!(server("publisher").every_space_set(), PermSet::EMPTY);
    }
}
