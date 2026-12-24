//! The token scopes of today (`read`, `deploy`, `deploy:<space>`, `run`,
//! `run:<space>`, `admin`) as sets of permissions (design `roles.md`, §5).

use super::{CATALOGUE, Kind, LegacyWord, Perm, PermSet};
use crate::api::tokens::{ScopeEntry, TokenScope};
use crate::id::SpaceName;
use std::collections::BTreeMap;

/// The permissions whose entry lists `word`.
pub const fn legacy_word(word: LegacyWord) -> PermSet {
    let mut bits = PermSet::EMPTY;
    let mut i = 0;
    while i < CATALOGUE.len() {
        let mut j = 0;
        while j < CATALOGUE[i].legacy.len() {
            if CATALOGUE[i].legacy[j] as u8 == word as u8 {
                bits = bits.with(CATALOGUE[i].perm);
            }
            j += 1;
        }
        i += 1;
    }
    bits
}

/// The sets of the roles an entry may name, by key. A key without a role
/// answers `None`, and its entry gives nothing.
pub trait RoleSets {
    fn space_role_set(&self, key: &str) -> Option<PermSet>;
    /// The server permissions, and the every-space permissions.
    fn server_role_set(&self, key: &str) -> Option<(PermSet, PermSet)>;
}

/// What the scopes of a credential give: some permissions everywhere, and
/// more in single spaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeGrant {
    everywhere: PermSet,
    limited: BTreeMap<SpaceName, PermSet>,
    /// A sign-in session or the word `admin`. No union of other entries
    /// counts as it.
    all: bool,
}

impl ScopeGrant {
    /// A sign-in session, or the word `admin`: everything.
    pub fn all() -> ScopeGrant {
        ScopeGrant {
            everywhere: PermSet::all(),
            limited: BTreeMap::new(),
            all: true,
        }
    }

    fn nothing() -> ScopeGrant {
        ScopeGrant {
            everywhere: PermSet::EMPTY,
            limited: BTreeMap::new(),
            all: false,
        }
    }

    /// `None` is a sign-in session. The words of a token combine by union.
    pub fn of_scopes(scopes: Option<&[TokenScope]>) -> ScopeGrant {
        let Some(scopes) = scopes else {
            return ScopeGrant::all();
        };
        let mut grant = ScopeGrant::nothing();
        for scope in scopes {
            if *scope == TokenScope::Admin {
                return ScopeGrant::all();
            }
            grant.add_word(scope);
        }
        grant
    }

    /// `None` is a sign-in session. The entries of a token combine by union.
    /// A key without a role gives nothing.
    pub fn of_entries(entries: Option<&[ScopeEntry]>, roles: &dyn RoleSets) -> ScopeGrant {
        let Some(entries) = entries else {
            return ScopeGrant::all();
        };
        let mut grant = ScopeGrant::nothing();
        for entry in entries {
            match entry {
                ScopeEntry::Word(TokenScope::Admin) => return ScopeGrant::all(),
                ScopeEntry::Word(word) => grant.add_word(word),
                ScopeEntry::Perm { perm, space } => {
                    grant.add_entry(space.as_ref(), PermSet::of(&[*perm]));
                }
                ScopeEntry::SpaceRole { role, space } => {
                    if let Some(set) = roles.space_role_set(role) {
                        grant.add_entry(space.as_ref(), set);
                    }
                }
                ScopeEntry::ServerRole { role } => {
                    if let Some((server, every_space)) = roles.server_role_set(role) {
                        grant.add_entry(None, server | every_space);
                    }
                }
            }
        }
        grant
    }

    /// Whether this is a sign-in session or a token with the word `admin`.
    pub fn is_all(&self) -> bool {
        self.all
    }

    fn add_word(&mut self, scope: &TokenScope) {
        let (space, word) = match scope {
            // The callers answer `admin` themselves, with everything.
            TokenScope::Admin => return,
            TokenScope::Read => (None, LegacyWord::Read),
            TokenScope::Deploy { space: None } => (None, LegacyWord::Deploy),
            TokenScope::Run { space: None } => (None, LegacyWord::Run),
            TokenScope::Deploy { space } => (space.as_ref(), LegacyWord::DeployIn),
            TokenScope::Run { space } => (space.as_ref(), LegacyWord::RunIn),
        };
        // Every word gives `space.open` already, by the catalogue.
        self.add_set(space, legacy_word(word));
    }

    /// Adds what a permission or a role entry gives. A galaxy permission
    /// reaches a token through a word only (galaxies, GX-55).
    fn add_entry(&mut self, space: Option<&SpaceName>, set: PermSet) {
        self.add_set(space, set.difference(PermSet::kind(Kind::Galaxy)));
    }

    /// Adds a set, and `space.open` where it gives a space permission.
    fn add_set(&mut self, space: Option<&SpaceName>, set: PermSet) {
        let set = if (set & PermSet::kind(Kind::Space)).is_empty() {
            set
        } else {
            set.with(Perm::SpaceOpen)
        };
        match space {
            None => self.everywhere = self.everywhere | set,
            Some(name) => {
                let held = self.limited.entry(name.clone()).or_default();
                *held = *held | set;
            }
        }
    }

    /// What the scopes give for a request about `space`, or about no space.
    pub fn covers(&self, space: Option<&SpaceName>) -> PermSet {
        match space.and_then(|name| self.limited.get(name)) {
            Some(more) => self.everywhere | *more,
            None => self.everywhere,
        }
    }

    /// The galaxy permissions the scope covers, in every galaxy: `read` those
    /// of the read class, `deploy` those of the change class, a sign-in
    /// session and `admin` all. `run`, a word limited to one space and every
    /// permission or role entry cover none (galaxies, GX-55).
    pub fn covers_galaxies(&self) -> PermSet {
        self.everywhere & PermSet::kind(Kind::Galaxy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::Class;

    fn grant(words: &[&str]) -> ScopeGrant {
        let scopes: Vec<TokenScope> = words.iter().map(|w| w.parse().unwrap()).collect();
        ScopeGrant::of_scopes(Some(&scopes))
    }

    const WORDS: [&str; 6] = [
        "read",
        "deploy",
        "deploy:sales",
        "run",
        "run:sales",
        "admin",
    ];

    fn subsets() -> Vec<Vec<&'static str>> {
        (0..64u32)
            .map(|mask| {
                (0..6)
                    .filter(|i| mask >> i & 1 == 1)
                    .map(|i| WORDS[i])
                    .collect()
            })
            .collect()
    }

    fn spaces() -> [Option<SpaceName>; 3] {
        [
            None,
            Some("sales".parse().unwrap()),
            Some("other".parse().unwrap()),
        ]
    }

    #[test]
    fn each_legacy_word_gives_what_the_table_of_section_5_says() {
        use Perm::*;
        let (sales, other): (SpaceName, SpaceName) =
            ("sales".parse().unwrap(), "other".parse().unwrap());
        let read_space = PermSet::kind(Kind::Space).of_class(Class::Read);
        let deploy_space = PermSet::kind(Kind::Space).without(SpaceRunsStart);
        let galaxy = |class| PermSet::kind(Kind::Galaxy).of_class(class);
        let read = read_space | PermSet::of(&[AccountRead, AccountTokens]) | galaxy(Class::Read);
        assert_eq!(grant(&["read"]).covers(None), read);
        assert_eq!(grant(&["read"]).covers(Some(&sales)), read);
        let deploy = deploy_space
            | PermSet::of(&[ServerSpacesCreate, AccountRead, AccountTokens, AccountEdit])
            | galaxy(Class::Change);
        assert_eq!(grant(&["deploy"]).covers(None), deploy);
        assert_eq!(grant(&["deploy:sales"]).covers(None), PermSet::EMPTY);
        assert_eq!(
            grant(&["deploy:sales"]).covers(Some(&sales)),
            deploy_space.with(ServerSpacesCreate)
        );
        assert_eq!(
            grant(&["deploy:sales"]).covers(Some(&other)),
            PermSet::EMPTY
        );
        assert_eq!(
            grant(&["run"]).covers(None),
            read_space.with(SpaceRunsStart).with(AccountRead)
        );
        assert_eq!(
            grant(&["run:sales"]).covers(Some(&sales)),
            read_space.with(SpaceRunsStart)
        );
        assert_eq!(grant(&["run:sales"]).covers(None), PermSet::EMPTY);
        assert_eq!(grant(&["admin"]).covers(None), PermSet::all());
        assert_eq!(ScopeGrant::of_scopes(None), ScopeGrant::all());
        assert_eq!(
            ScopeGrant::of_scopes(Some(&[])).covers(None),
            PermSet::EMPTY
        );
    }

    /// Review Focus 5: the permission of uploaded programs and those of
    /// galaxies are the only change to what the words and the seeded roles
    /// give. The galaxy permissions of the words are those that
    /// [`ScopeGrant::covers_galaxies`] answers.
    #[test]
    fn the_words_and_seeded_roles_differ_only_by_the_new_permissions() {
        use crate::permissions::{RoleKind, seeded};
        const NEW: Perm = Perm::SpaceDeployBinary;
        let sales: SpaceName = "sales".parse().unwrap();
        let galaxy = PermSet::kind(Kind::Galaxy);
        let old_names = |set: PermSet| set.without(NEW).difference(galaxy).names();

        // The words. `admin` is the whole catalogue: the other tests list it.
        const READ: [&str; 7] = [
            "space.access.read",
            "space.deployments.read",
            "space.logs.read",
            "space.open",
            "space.outputs.read",
            "space.runs.read",
            "space.settings.read",
        ];
        const DEPLOY: [&str; 16] = [
            "server.spaces.create",
            "space.access.manage",
            "space.access.read",
            "space.addresses.manage",
            "space.delete",
            "space.deploy",
            "space.deployments.read",
            "space.logs.read",
            "space.notifications.manage",
            "space.open",
            "space.outputs.read",
            "space.runs.read",
            "space.schedule.edit",
            "space.secrets.edit",
            "space.settings.edit",
            "space.settings.read",
        ];
        let with = |more: &[&'static str], base: &[&'static str]| {
            let mut all: Vec<&str> = more.iter().chain(base).copied().collect();
            all.sort_unstable();
            all
        };
        for (word, gives, before) in [
            (
                "read",
                false,
                with(&["account.read", "account.tokens"], &READ),
            ),
            (
                "deploy",
                true,
                with(&["account.edit", "account.read", "account.tokens"], &DEPLOY),
            ),
            ("deploy:sales", true, DEPLOY.to_vec()),
            (
                "run",
                false,
                with(&["account.read", "space.runs.start"], &READ),
            ),
            ("run:sales", false, with(&["space.runs.start"], &READ)),
        ] {
            let covered = grant(&[word]).covers(Some(&sales));
            assert_eq!(covered.contains(NEW), gives, "{word}");
            assert_eq!(old_names(covered), before, "{word}");
            assert_eq!(covered & galaxy, grant(&[word]).covers_galaxies(), "{word}");
        }
        assert!(grant(&["admin"]).covers(None).contains(NEW));

        // The seeded roles.
        const SPACE_VIEWER: [&str; 2] = ["space.open", "space.runs.read"];
        const SPACE_COLLABORATOR: [&str; 11] = [
            "space.deploy",
            "space.deployments.read",
            "space.logs.read",
            "space.open",
            "space.outputs.read",
            "space.runs.read",
            "space.runs.start",
            "space.schedule.edit",
            "space.secrets.edit",
            "space.settings.edit",
            "space.settings.read",
        ];
        const SPACE_OWNER: [&str; 16] = [
            "space.access.manage",
            "space.access.read",
            "space.addresses.manage",
            "space.delete",
            "space.deploy",
            "space.deployments.read",
            "space.logs.read",
            "space.notifications.manage",
            "space.open",
            "space.outputs.read",
            "space.runs.read",
            "space.runs.start",
            "space.schedule.edit",
            "space.secrets.edit",
            "space.settings.edit",
            "space.settings.read",
        ];
        // With the two of GX-6 and GX-7, which `admin` alone holds.
        const SERVER_ADMIN: [&str; 18] = [
            "server.backends.manage",
            "server.content_types.manage",
            "server.domains.attach",
            "server.events.read",
            "server.galaxies.create",
            "server.galaxies.manage",
            "server.groups.manage",
            "server.groups.read",
            "server.integrations.manage",
            "server.mail.test",
            "server.nodes.manage",
            "server.rebuilds.manage",
            "server.roles.manage",
            "server.spaces.create",
            "server.status.read",
            "server.tokens.manage",
            "server.users.manage",
            "server.users.read",
        ];
        for (key, holds, before) in [
            ("viewer", false, &SPACE_VIEWER[..]),
            ("collaborator", false, &SPACE_COLLABORATOR[..]),
            ("owner", true, &SPACE_OWNER[..]),
        ] {
            let role = seeded(RoleKind::Space, key).unwrap();
            assert_eq!(role.perms.contains(NEW), holds, "space role {key}");
            assert_eq!(old_names(role.perms), before, "space role {key}");
            assert!((role.perms & galaxy).is_empty(), "space role {key}");
        }
        // A server role holds no space permission itself: `admin` gives it
        // through `owner`, `publisher` may use it and gives it nowhere.
        for (key, reaches, gives, before) in [
            ("viewer", false, false, &[][..]),
            ("publisher", true, false, &["server.spaces.create"][..]),
            ("admin", true, true, &SERVER_ADMIN[..]),
        ] {
            let role = seeded(RoleKind::Server, key).unwrap();
            assert!(!role.perms.contains(NEW), "server role {key}");
            assert_eq!(old_names(role.perms), before, "server role {key}");
            assert!((role.perms & galaxy).is_empty(), "server role {key}");
            assert_eq!(role.reach_set().contains(NEW), reaches, "reach of {key}");
            assert_eq!(
                role.every_space_set().contains(NEW),
                gives,
                "every space of {key}"
            );
        }
    }

    #[test]
    fn the_words_of_a_token_combine_by_union() {
        for subset in subsets() {
            let together = grant(&subset);
            for space in spaces() {
                let union = subset.iter().fold(PermSet::EMPTY, |all, w| {
                    all | grant(&[w]).covers(space.as_ref())
                });
                assert_eq!(
                    together.covers(space.as_ref()),
                    union,
                    "{subset:?} {space:?}"
                );
            }
        }
    }

    const K2: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";
    const K4: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a64";
    const K_GONE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a6f";

    /// `log-reader`, `account-manager` and an auditor, whose every-space
    /// role is `viewer`.
    struct Roles;

    impl RoleSets for Roles {
        fn space_role_set(&self, key: &str) -> Option<PermSet> {
            (key == K2).then(|| {
                PermSet::of(&[
                    Perm::SpaceOpen,
                    Perm::SpaceLogsRead,
                    Perm::SpaceDeploymentsRead,
                ])
            })
        }

        fn server_role_set(&self, key: &str) -> Option<(PermSet, PermSet)> {
            match key {
                K4 => Some((
                    PermSet::of(&[
                        Perm::ServerSpacesCreate,
                        Perm::ServerUsersRead,
                        Perm::ServerUsersManage,
                    ]),
                    PermSet::EMPTY,
                )),
                "auditor" => Some((PermSet::EMPTY, viewer_set())),
                _ => None,
            }
        }
    }

    fn viewer_set() -> PermSet {
        PermSet::of(&[Perm::SpaceOpen, Perm::SpaceRunsRead])
    }

    fn entries(texts: &[&str]) -> ScopeGrant {
        let entries: Vec<ScopeEntry> = texts
            .iter()
            .map(|t| {
                // `auditor` stands for a key: the parsers want a UUID.
                if *t == "server-role:auditor" {
                    ScopeEntry::ServerRole {
                        role: "auditor".to_owned(),
                    }
                } else {
                    ScopeEntry::parse_stored(t).unwrap()
                }
            })
            .collect();
        ScopeGrant::of_entries(Some(&entries), &Roles)
    }

    #[test]
    fn an_entry_gives_what_the_table_says() {
        use Perm::*;
        let (sales, other): (SpaceName, SpaceName) =
            ("sales".parse().unwrap(), "other".parse().unwrap());
        let (sales, other) = (Some(&sales), Some(&other));

        let logs = entries(&["space.logs.read:sales"]);
        assert_eq!(logs.covers(sales), PermSet::of(&[SpaceLogsRead, SpaceOpen]));
        assert_eq!(logs.covers(None), PermSet::EMPTY);
        assert_eq!(logs.covers(other), PermSet::EMPTY);

        let deploy = entries(&["space.deploy"]);
        assert_eq!(deploy.covers(None), PermSet::of(&[SpaceDeploy, SpaceOpen]));
        assert_eq!(deploy.covers(other), deploy.covers(None));

        assert_eq!(
            entries(&["server.users.read"]).covers(None),
            PermSet::of(&[ServerUsersRead])
        );
        let create = entries(&["server.spaces.create:sales"]);
        assert_eq!(create.covers(sales), PermSet::of(&[ServerSpacesCreate]));
        assert_eq!(create.covers(None), PermSet::EMPTY);
        assert_eq!(
            entries(&["account.edit"]).covers(None),
            PermSet::of(&[AccountEdit])
        );

        let reader = entries(&[&format!("space-role:{K2}:sales")]);
        assert_eq!(
            reader.covers(sales),
            PermSet::of(&[SpaceOpen, SpaceLogsRead, SpaceDeploymentsRead])
        );
        assert_eq!(reader.covers(other), PermSet::EMPTY);
        assert_eq!(reader.covers(None), PermSet::EMPTY);

        let auditor = entries(&["server-role:auditor"]);
        assert_eq!(auditor.covers(sales), viewer_set());
        assert_eq!(auditor.covers(other), viewer_set());
        assert_eq!(
            entries(&[&format!("server-role:{K4}")]).covers(None),
            PermSet::of(&[ServerSpacesCreate, ServerUsersRead, ServerUsersManage])
        );

        let two = entries(&["space.logs.read:sales", "space.deploy:other"]);
        assert_eq!(two.covers(sales), PermSet::of(&[SpaceLogsRead, SpaceOpen]));
        assert_eq!(two.covers(other), PermSet::of(&[SpaceDeploy, SpaceOpen]));
        assert_eq!(two.covers(None), PermSet::EMPTY);
    }

    #[test]
    fn what_a_scope_covers_of_galaxies() {
        use Perm::*;
        let all = PermSet::kind(Kind::Galaxy);
        let read = PermSet::of(&[GalaxyOpen, GalaxyEventsRead]);
        assert_eq!(all.len(), 8);
        assert_eq!(ScopeGrant::of_scopes(None).covers_galaxies(), all);
        assert_eq!(ScopeGrant::of_entries(None, &Roles).covers_galaxies(), all);
        let space_role = format!("space-role:{K2}");
        for (texts, want) in [
            (&["admin"][..], all),
            (&["read"], read),
            (&["deploy"], all.difference(read)),
            (&["read", "deploy"], all),
            (&["run"], PermSet::EMPTY),
            (&["deploy:sales"], PermSet::EMPTY),
            (&["run:sales"], PermSet::EMPTY),
            (&["read", "deploy:sales", "run"], read),
            (&["server-role:auditor"], PermSet::EMPTY),
            (&[&space_role], PermSet::EMPTY),
            (&["space.open", "space.deploy"], PermSet::EMPTY),
            (
                &["server.galaxies.create", "server.galaxies.manage"],
                PermSet::EMPTY,
            ),
            (&[], PermSet::EMPTY),
        ] {
            assert_eq!(entries(texts).covers_galaxies(), want, "{texts:?}");
        }
        // Not in the space the entry names either.
        let sales: SpaceName = "sales".parse().unwrap();
        for word in ["deploy:sales", "run:sales"] {
            assert!(
                (grant(&[word]).covers(Some(&sales)) & all).is_empty(),
                "{word}"
            );
        }
    }

    /// GX-55: only a word gives a galaxy permission. A role or an entry that
    /// held one, by a mistake elsewhere, gives none.
    #[test]
    fn no_role_and_no_permission_entry_gives_a_galaxy_permission() {
        struct Wide;
        impl RoleSets for Wide {
            fn space_role_set(&self, _: &str) -> Option<PermSet> {
                Some(PermSet::all())
            }
            fn server_role_set(&self, _: &str) -> Option<(PermSet, PermSet)> {
                Some((PermSet::all(), PermSet::all()))
            }
        }
        let galaxy = PermSet::kind(Kind::Galaxy);
        for entry in [
            ScopeEntry::ServerRole {
                role: "admin".to_owned(),
            },
            ScopeEntry::SpaceRole {
                role: "owner".to_owned(),
                space: None,
            },
            ScopeEntry::Perm {
                perm: Perm::GalaxyOpen,
                space: None,
            },
        ] {
            let grant = ScopeGrant::of_entries(Some(std::slice::from_ref(&entry)), &Wide);
            assert!(grant.covers_galaxies().is_empty(), "{entry}");
            assert!((grant.covers(None) & galaxy).is_empty(), "{entry}");
        }
    }

    #[test]
    fn a_key_without_a_role_gives_nothing() {
        let gone = [
            format!("space-role:{K_GONE}"),
            format!("space-role:{K_GONE}:sales"),
            format!("server-role:{K_GONE}"),
        ];
        let gone: Vec<&str> = gone.iter().map(String::as_str).collect();
        let sales: SpaceName = "sales".parse().unwrap();
        for space in [None, Some(&sales)] {
            assert_eq!(entries(&gone).covers(space), PermSet::EMPTY);
            let mut with_read = gone.clone();
            with_read.push("read");
            assert_eq!(entries(&with_read), grant(&["read"]));
        }
    }

    #[test]
    fn words_as_entries_give_what_of_scopes_gives() {
        for subset in subsets() {
            assert_eq!(entries(&subset), grant(&subset), "{subset:?}");
        }
        assert_eq!(
            ScopeGrant::of_entries(None, &Roles),
            ScopeGrant::of_scopes(None)
        );
        assert_eq!(entries(&[]).covers(None), PermSet::EMPTY);
    }

    #[test]
    fn only_a_session_and_the_word_admin_are_all() {
        assert!(ScopeGrant::of_entries(None, &Roles).is_all());
        assert!(entries(&["admin"]).is_all());
        assert!(entries(&["read", "admin"]).is_all());
        for other in [&["server-role:admin"][..], &["read", "deploy", "run"], &[]] {
            assert!(!entries(other).is_all(), "{other:?}");
        }
    }

    #[test]
    fn a_scope_that_gives_a_space_permission_in_a_space_also_gives_space_open_there() {
        let space_perms = PermSet::kind(Kind::Space);
        for subset in subsets() {
            for space in spaces() {
                let covered = grant(&subset).covers(space.as_ref());
                if !(covered & space_perms).is_empty() {
                    assert!(covered.contains(Perm::SpaceOpen), "{subset:?} {space:?}");
                }
            }
        }
    }
}
