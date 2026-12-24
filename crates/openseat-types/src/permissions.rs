//! The permission catalogue (design `roles.md`, §1, and for galaxies
//! `galaxies.md`, part A §2): every permission, its kind and class, and the
//! legacy token words that give it.
//!
//! Every access check of the Hub decides from this catalogue, through the
//! roles read from the database (`openseat-auth`'s evaluation); the seeded
//! roles are the sets written here, and the oracle of the access functions
//! compares those of before galaxies with the checks of before.

mod legacy;
mod seeded;
mod set;

pub use legacy::{RoleSets, ScopeGrant, legacy_word};
pub use seeded::{Reach, RoleKind, SEEDED, SeededRole, seeded};
pub use set::PermSet;

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// One permission. The number is its place in [`CATALOGUE`] and its bit in a
/// [`PermSet`]; nothing stores it.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Perm {
    SpaceOpen = 0,
    SpaceRunsRead = 1,
    SpaceLogsRead = 2,
    SpaceDeploymentsRead = 3,
    SpaceSettingsRead = 4,
    SpaceOutputsRead = 5,
    SpaceDeploy = 6,
    SpaceSettingsEdit = 7,
    SpaceScheduleEdit = 8,
    SpaceSecretsEdit = 9,
    SpaceRunsStart = 10,
    SpaceAccessRead = 11,
    SpaceAccessManage = 12,
    SpaceAddressesManage = 13,
    SpaceNotificationsManage = 14,
    SpaceDelete = 15,
    SpaceDeployBinary = 16,
    ServerSpacesCreate = 17,
    ServerUsersRead = 18,
    ServerUsersManage = 19,
    ServerGroupsRead = 20,
    ServerGroupsManage = 21,
    ServerStatusRead = 22,
    ServerEventsRead = 23,
    ServerBackendsManage = 24,
    ServerNodesManage = 25,
    ServerRebuildsManage = 26,
    ServerIntegrationsManage = 27,
    ServerContentTypesManage = 28,
    ServerMailTest = 29,
    ServerDomainsAttach = 30,
    ServerTokensManage = 31,
    ServerRolesManage = 32,
    ServerGalaxiesCreate = 33,
    ServerGalaxiesManage = 34,
    AccountRead = 35,
    AccountEdit = 36,
    AccountTokens = 37,
    GalaxyOpen = 38,
    GalaxyEventsRead = 39,
    GalaxySpacesCreate = 40,
    GalaxyMembersManage = 41,
    GalaxyVolumesManage = 42,
    GalaxySpacesTransfer = 43,
    GalaxySettingsEdit = 44,
    GalaxyDelete = 45,
}

/// What a permission is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Space,
    Server,
    Account,
    /// What an account may do with a galaxy (galaxies, part A §2).
    Galaxy,
}

/// Whether a permission only reads or may change something.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    Read,
    Change,
}

/// A word of the token scopes of today that gives a permission.
/// `DeployIn` is `deploy:<space>` and `RunIn` is `run:<space>`. `admin` gives
/// everything and is named by no permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LegacyWord {
    Read,
    Deploy,
    DeployIn,
    Run,
    RunIn,
}

/// One line of the catalogue.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub perm: Perm,
    pub name: &'static str,
    pub kind: Kind,
    pub class: Class,
    pub description: &'static str,
    pub legacy: &'static [LegacyWord],
    /// The permission this one was split from. None is split yet.
    pub parent: Option<Perm>,
    /// Held by an administrator only, and not yet given to any other role.
    pub reserved: bool,
}

const RD: &[LegacyWord] = &[
    LegacyWord::Read,
    LegacyWord::Deploy,
    LegacyWord::DeployIn,
    LegacyWord::Run,
    LegacyWord::RunIn,
];
const DP: &[LegacyWord] = &[LegacyWord::Deploy, LegacyWord::DeployIn];
const RN: &[LegacyWord] = &[LegacyWord::Run, LegacyWord::RunIn];
const NONE: &[LegacyWord] = &[];

/// Every permission, in the order of [`Perm`].
pub const CATALOGUE: [Entry; 46] = [
    Entry {
        perm: Perm::SpaceOpen,
        name: "space.open",
        kind: Kind::Space,
        class: Class::Read,
        description: "Open the space and see it in lists.",
        legacy: RD,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceRunsRead,
        name: "space.runs.read",
        kind: Kind::Space,
        class: Class::Read,
        description: "Read the runs of the space, without their values.",
        legacy: RD,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceLogsRead,
        name: "space.logs.read",
        kind: Kind::Space,
        class: Class::Read,
        description: "Read the logs and events of the space.",
        legacy: RD,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceDeploymentsRead,
        name: "space.deployments.read",
        kind: Kind::Space,
        class: Class::Read,
        description: "Read the deployments, versions and changes of the space.",
        legacy: RD,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceSettingsRead,
        name: "space.settings.read",
        kind: Kind::Space,
        class: Class::Read,
        description: "Read the settings, schedule, source and secret names of the space.",
        legacy: RD,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceOutputsRead,
        name: "space.outputs.read",
        kind: Kind::Space,
        class: Class::Read,
        description: "Read the outputs of the space and the values of its runs.",
        legacy: RD,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceDeploy,
        name: "space.deploy",
        kind: Kind::Space,
        class: Class::Change,
        description: "Upload, deploy, roll back and restart, and set the source.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceSettingsEdit,
        name: "space.settings.edit",
        kind: Kind::Space,
        class: Class::Change,
        description: "Change the title and settings of the space.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceScheduleEdit,
        name: "space.schedule.edit",
        kind: Kind::Space,
        class: Class::Change,
        description: "Set, pause and resume the schedule of the space.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceSecretsEdit,
        name: "space.secrets.edit",
        kind: Kind::Space,
        class: Class::Change,
        description: "Set and delete the secrets of the space.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceRunsStart,
        name: "space.runs.start",
        kind: Kind::Space,
        class: Class::Change,
        description: "Start and cancel runs of the space.",
        legacy: RN,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceAccessRead,
        name: "space.access.read",
        kind: Kind::Space,
        class: Class::Read,
        description: "Read who may use the space and its addresses.",
        legacy: RD,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceAccessManage,
        name: "space.access.manage",
        kind: Kind::Space,
        class: Class::Change,
        description: "Change the visibility and the access rules of the space.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceAddressesManage,
        name: "space.addresses.manage",
        kind: Kind::Space,
        class: Class::Change,
        description: "Add and remove addresses and set the primary address.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceNotificationsManage,
        name: "space.notifications.manage",
        kind: Kind::Space,
        class: Class::Change,
        description: "Manage the mail and notification settings of the space.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceDelete,
        name: "space.delete",
        kind: Kind::Space,
        class: Class::Change,
        description: "Delete the space.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::SpaceDeployBinary,
        name: "space.deploy_binary",
        kind: Kind::Space,
        class: Class::Change,
        description: "Deploy and roll back to a program that was uploaded, not built by the Hub.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerSpacesCreate,
        name: "server.spaces.create",
        kind: Kind::Server,
        class: Class::Change,
        description: "Create spaces.",
        legacy: DP,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerUsersRead,
        name: "server.users.read",
        kind: Kind::Server,
        class: Class::Read,
        description: "Read the accounts and their identities.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerUsersManage,
        name: "server.users.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Create, change and delete accounts and their identities.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerGroupsRead,
        name: "server.groups.read",
        kind: Kind::Server,
        class: Class::Read,
        description: "Read the groups.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerGroupsManage,
        name: "server.groups.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Create, change and delete groups.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerStatusRead,
        name: "server.status.read",
        kind: Kind::Server,
        class: Class::Read,
        description: "Read the status of the server, its backends and nodes.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerEventsRead,
        name: "server.events.read",
        kind: Kind::Server,
        class: Class::Read,
        description: "Read the audit log of the server.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerBackendsManage,
        name: "server.backends.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Change the state of a backend.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerNodesManage,
        name: "server.nodes.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Confirm and drain nodes.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerRebuildsManage,
        name: "server.rebuilds.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Start and cancel rebuilds.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerIntegrationsManage,
        name: "server.integrations.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Manage integrations and attach them to spaces as services.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerContentTypesManage,
        name: "server.content_types.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Check and reload the content types.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerMailTest,
        name: "server.mail.test",
        kind: Kind::Server,
        class: Class::Change,
        description: "Send a test mail.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerDomainsAttach,
        name: "server.domains.attach",
        kind: Kind::Server,
        class: Class::Change,
        description: "Attach a custom domain to a space.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerTokensManage,
        name: "server.tokens.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "List, create and revoke the tokens of other accounts.",
        legacy: NONE,
        parent: None,
        reserved: true,
    },
    Entry {
        perm: Perm::ServerRolesManage,
        name: "server.roles.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Create, change and delete roles.",
        legacy: NONE,
        parent: None,
        reserved: true,
    },
    Entry {
        perm: Perm::ServerGalaxiesCreate,
        name: "server.galaxies.create",
        kind: Kind::Server,
        class: Class::Change,
        description: "Create galaxies and name their first owner.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::ServerGalaxiesManage,
        name: "server.galaxies.manage",
        kind: Kind::Server,
        class: Class::Change,
        description: "Open every galaxy, set its bounds and restore its volumes.",
        legacy: NONE,
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::AccountRead,
        name: "account.read",
        kind: Kind::Account,
        class: Class::Read,
        description: "Read your account, the spaces list and your connections.",
        legacy: &[LegacyWord::Read, LegacyWord::Deploy, LegacyWord::Run],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::AccountEdit,
        name: "account.edit",
        kind: Kind::Account,
        class: Class::Change,
        description: "Change your mail switch and withdraw your grants.",
        legacy: &[LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::AccountTokens,
        name: "account.tokens",
        kind: Kind::Account,
        class: Class::Change,
        description: "List, create and revoke your own tokens.",
        legacy: &[LegacyWord::Read, LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxyOpen,
        name: "galaxy.open",
        kind: Kind::Galaxy,
        class: Class::Read,
        description: "Open the galaxy: its bounds, members and volumes, and the list of its spaces.",
        legacy: &[LegacyWord::Read, LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxyEventsRead,
        name: "galaxy.events.read",
        kind: Kind::Galaxy,
        class: Class::Read,
        description: "Read the audit records of the galaxy.",
        legacy: &[LegacyWord::Read, LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxySpacesCreate,
        name: "galaxy.spaces.create",
        kind: Kind::Galaxy,
        class: Class::Change,
        description: "Create spaces in the galaxy and move spaces into it.",
        legacy: &[LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxyMembersManage,
        name: "galaxy.members.manage",
        kind: Kind::Galaxy,
        class: Class::Change,
        description: "Add, change and remove the members of the galaxy.",
        legacy: &[LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxyVolumesManage,
        name: "galaxy.volumes.manage",
        kind: Kind::Galaxy,
        class: Class::Change,
        description: "Create, resize, delete, mount and unmount the volumes of the galaxy.",
        legacy: &[LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxySpacesTransfer,
        name: "galaxy.spaces.transfer",
        kind: Kind::Galaxy,
        class: Class::Change,
        description: "Offer a space of the galaxy to an account, and withdraw the offer.",
        legacy: &[LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxySettingsEdit,
        name: "galaxy.settings.edit",
        kind: Kind::Galaxy,
        class: Class::Change,
        description: "Change the title and the description of the galaxy.",
        legacy: &[LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
    Entry {
        perm: Perm::GalaxyDelete,
        name: "galaxy.delete",
        kind: Kind::Galaxy,
        class: Class::Change,
        description: "Delete the galaxy when it is empty.",
        legacy: &[LegacyWord::Deploy],
        parent: None,
        reserved: false,
    },
];

static TABLE: [Entry; 46] = CATALOGUE;

impl Perm {
    /// Every permission, in catalogue order.
    pub const ALL: [Perm; 46] = {
        let mut all = [Perm::SpaceOpen; 46];
        let mut i = 0;
        while i < 46 {
            all[i] = CATALOGUE[i].perm;
            i += 1;
        }
        all
    };

    pub const fn entry(self) -> &'static Entry {
        &TABLE[self as usize]
    }

    pub const fn name(self) -> &'static str {
        self.entry().name
    }

    pub const fn kind(self) -> Kind {
        self.entry().kind
    }

    pub const fn class(self) -> Class {
        self.entry().class
    }
}

impl fmt::Display for Perm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A text that is not the name of a permission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownPerm(pub String);

impl fmt::Display for UnknownPerm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` is not a permission", self.0)
    }
}

impl std::error::Error for UnknownPerm {}

impl FromStr for Perm {
    type Err = UnknownPerm;

    fn from_str(s: &str) -> Result<Perm, UnknownPerm> {
        CATALOGUE
            .iter()
            .find(|e| e.name == s)
            .map(|e| e.perm)
            .ok_or_else(|| UnknownPerm(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn the_catalogue_is_the_forty_six_permissions_of_the_designs_in_order() {
        let names: Vec<_> = Perm::ALL.iter().map(|p| p.name()).collect();
        assert_eq!(
            names,
            [
                "space.open",
                "space.runs.read",
                "space.logs.read",
                "space.deployments.read",
                "space.settings.read",
                "space.outputs.read",
                "space.deploy",
                "space.settings.edit",
                "space.schedule.edit",
                "space.secrets.edit",
                "space.runs.start",
                "space.access.read",
                "space.access.manage",
                "space.addresses.manage",
                "space.notifications.manage",
                "space.delete",
                "space.deploy_binary",
                "server.spaces.create",
                "server.users.read",
                "server.users.manage",
                "server.groups.read",
                "server.groups.manage",
                "server.status.read",
                "server.events.read",
                "server.backends.manage",
                "server.nodes.manage",
                "server.rebuilds.manage",
                "server.integrations.manage",
                "server.content_types.manage",
                "server.mail.test",
                "server.domains.attach",
                "server.tokens.manage",
                "server.roles.manage",
                "server.galaxies.create",
                "server.galaxies.manage",
                "account.read",
                "account.edit",
                "account.tokens",
                "galaxy.open",
                "galaxy.events.read",
                "galaxy.spaces.create",
                "galaxy.members.manage",
                "galaxy.volumes.manage",
                "galaxy.spaces.transfer",
                "galaxy.settings.edit",
                "galaxy.delete",
            ]
        );
        for (i, e) in CATALOGUE.iter().enumerate() {
            assert_eq!(e.perm as usize, i);
            assert_eq!(e.perm.entry().name, e.name);
        }
    }

    #[test]
    fn kinds_classes_and_reservations_are_those_of_the_design() {
        assert_eq!(
            (
                PermSet::kind(Kind::Space).len(),
                PermSet::kind(Kind::Server).len(),
                PermSet::kind(Kind::Account).len(),
                PermSet::kind(Kind::Galaxy).len()
            ),
            (17, 18, 3, 8)
        );
        let read = |k| PermSet::kind(k).of_class(Class::Read).names();
        assert_eq!(
            read(Kind::Space),
            [
                "space.access.read",
                "space.deployments.read",
                "space.logs.read",
                "space.open",
                "space.outputs.read",
                "space.runs.read",
                "space.settings.read"
            ]
        );
        assert_eq!(
            read(Kind::Server),
            [
                "server.events.read",
                "server.groups.read",
                "server.status.read",
                "server.users.read"
            ]
        );
        assert_eq!(read(Kind::Account), ["account.read"]);
        let reserved: Vec<_> = CATALOGUE
            .iter()
            .filter(|e| e.reserved)
            .map(|e| e.name)
            .collect();
        assert_eq!(reserved, ["server.tokens.manage", "server.roles.manage"]);
        assert!(
            CATALOGUE.iter().all(|e| e.parent.is_none()),
            "no permission is split yet (AC-24)"
        );
    }

    #[test]
    fn the_catalogue_has_the_galaxy_permissions() {
        use Perm::*;
        assert_eq!(CATALOGUE.len(), 46);
        // Each fits its own bit of a set.
        assert_eq!(PermSet::all().len(), 46);
        assert!(Perm::ALL.iter().all(|p| PermSet::of(&[*p]).len() == 1));
        let galaxy = PermSet::kind(Kind::Galaxy);
        assert_eq!(
            galaxy.of_class(Class::Read),
            PermSet::of(&[GalaxyOpen, GalaxyEventsRead])
        );
        assert_eq!(
            galaxy.of_class(Class::Change),
            PermSet::of(&[
                GalaxySpacesCreate,
                GalaxyMembersManage,
                GalaxyVolumesManage,
                GalaxySpacesTransfer,
                GalaxySettingsEdit,
                GalaxyDelete,
            ])
        );
        // GX-6, GX-7: of the seeded roles only `admin` holds the two of the
        // server, and no server or space role holds a galaxy permission.
        for p in [ServerGalaxiesCreate, ServerGalaxiesManage] {
            assert_eq!((p.kind(), p.class()), (Kind::Server, Class::Change), "{p}");
            let holders: Vec<_> = SEEDED
                .iter()
                .filter(|r| r.perms.contains(p))
                .map(|r| (r.kind, r.key))
                .collect();
            assert_eq!(holders, [(RoleKind::Server, "admin")], "{p}");
        }
        for r in SEEDED.iter().filter(|r| r.kind != RoleKind::Galaxy) {
            let all = r.perms | r.reach_set() | r.every_space_set();
            assert!((all & galaxy).is_empty(), "{:?} {}", r.kind, r.key);
        }
    }

    #[test]
    fn each_permission_declares_the_legacy_words_of_section_5() {
        use LegacyWord::*;
        use Perm::*;
        let set = |w: &[LegacyWord]| w.iter().map(|x| format!("{x:?}")).collect::<BTreeSet<_>>();
        let of = |p: Perm| {
            p.entry()
                .legacy
                .iter()
                .map(|x| format!("{x:?}"))
                .collect::<BTreeSet<_>>()
        };
        let all = [Read, Deploy, DeployIn, Run, RunIn];
        for p in [
            SpaceOpen,
            SpaceRunsRead,
            SpaceLogsRead,
            SpaceDeploymentsRead,
            SpaceSettingsRead,
            SpaceOutputsRead,
            SpaceAccessRead,
        ] {
            assert_eq!(of(p), set(&all), "{p}");
        }
        for p in [
            SpaceDeploy,
            SpaceSettingsEdit,
            SpaceScheduleEdit,
            SpaceSecretsEdit,
            SpaceAccessManage,
            SpaceAddressesManage,
            SpaceNotificationsManage,
            SpaceDelete,
            SpaceDeployBinary,
            ServerSpacesCreate,
        ] {
            assert_eq!(of(p), set(&[Deploy, DeployIn]), "{p}");
        }
        assert_eq!(of(SpaceRunsStart), set(&[Run, RunIn]));
        for p in Perm::ALL {
            if p.kind() == Kind::Server && p != ServerSpacesCreate {
                assert!(p.entry().legacy.is_empty(), "{p}");
            }
            // GX-55: only the two whole words give anything of a galaxy.
            if p.kind() == Kind::Galaxy {
                let words = match p.class() {
                    Class::Read => set(&[Read, Deploy]),
                    Class::Change => set(&[Deploy]),
                };
                assert_eq!(of(p), words, "{p}");
            }
        }
        assert_eq!(of(AccountRead), set(&[Read, Deploy, Run]));
        assert_eq!(of(AccountTokens), set(&[Read, Deploy]));
        assert_eq!(of(AccountEdit), set(&[Deploy]));
    }

    #[test]
    fn a_permission_is_found_by_its_name_and_by_no_other_text() {
        for p in Perm::ALL {
            assert_eq!(p.name().parse::<Perm>(), Ok(p));
            assert_eq!(p.to_string(), p.name());
        }
        for text in ["space.nope", "SPACE.OPEN", "space.open ", "", "*", "read"] {
            assert!(text.parse::<Perm>().is_err(), "{text:?}");
        }
        assert_eq!(
            "x".parse::<Perm>().unwrap_err().to_string(),
            "`x` is not a permission"
        );
    }

    #[test]
    fn each_description_is_one_short_sentence() {
        let mut seen = BTreeSet::new();
        for e in &CATALOGUE {
            let d = e.description;
            assert!(!d.is_empty() && d.chars().count() <= 100, "{}", e.name);
            assert!(
                d.starts_with(|c: char| c.is_ascii_uppercase()),
                "{}",
                e.name
            );
            assert!(
                d.ends_with('.') && !d[..d.len() - 1].contains('.'),
                "{}",
                e.name
            );
            assert!(seen.insert(d), "{} repeats a description", e.name);
        }
    }
}
