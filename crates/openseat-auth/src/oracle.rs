//! The oracle of the roles design: the access decisions of the release
//! before the permission catalogue, kept as code, and the same decisions
//! made from the seeded permission sets. Tests compare them case by case,
//! so that the seeded roles are proved to give today's access.
//!
//! Only tests use this module (the Hub's tests through the `testing`
//! feature). Nothing in a release calls it.

/// The decisions of the release before AC4, kept so that later pieces can be
/// compared with them. They change only to follow a fix of the originals.
pub mod kept {
    use crate::access::{SpaceAccess, Subject, Who};
    use openseat_store::model::{AccessRule, Principal, ServerRole, SpaceRole};
    use openseat_types::api::tokens::{Needed, TokenScope};
    use openseat_types::id::{GroupId, SpaceName, UserId};
    use openseat_types::project::Visibility;

    const fn rank(role: SpaceRole) -> u8 {
        match role {
            SpaceRole::Unknown | SpaceRole::Custom(_) => 0,
            SpaceRole::Viewer => 1,
            SpaceRole::Collaborator => 2,
            SpaceRole::Owner => 3,
        }
    }

    pub fn space_role(subject: &Subject, space: &SpaceAccess<'_>) -> Option<SpaceRole> {
        match subject.role {
            ServerRole::Unknown | ServerRole::Custom(_) => return None,
            ServerRole::Admin => return Some(SpaceRole::Owner),
            _ => {}
        }
        let owned = space
            .owner
            .is_user(subject.user_id)
            .then_some(SpaceRole::Owner);
        let granted = space
            .rules
            .iter()
            .filter(|rule| match rule.principal {
                Principal::User(id) => id == subject.user_id,
                Principal::Group(id) => subject.groups.contains(&id),
            })
            .map(|rule| rule.role)
            .filter(|role| *role != SpaceRole::Unknown);
        let best = owned.into_iter().chain(granted).max_by_key(|r| rank(*r))?;
        Some(match subject.role {
            ServerRole::Viewer => SpaceRole::Viewer,
            _ => best,
        })
    }

    pub fn named_role(
        user: UserId,
        role: ServerRole,
        groups: &[GroupId],
        rules: &[AccessRule],
    ) -> Option<SpaceRole> {
        if role == ServerRole::Unknown {
            return None;
        }
        let best = rules
            .iter()
            .filter(|rule| match rule.principal {
                Principal::User(id) => id == user,
                Principal::Group(id) => groups.contains(&id),
            })
            .map(|rule| rule.role)
            .filter(|role| *role != SpaceRole::Unknown)
            .max_by_key(|r| rank(*r))?;
        Some(match role {
            ServerRole::Viewer => SpaceRole::Viewer,
            _ => best,
        })
    }

    fn at_least(subject: &Subject, space: &SpaceAccess<'_>, needed: SpaceRole) -> bool {
        space_role(subject, space).is_some_and(|role| rank(role) >= rank(needed))
    }

    pub fn without_admin_role(subject: &Subject) -> Subject {
        let mut plain = subject.clone();
        if plain.role == ServerRole::Admin {
            plain.role = ServerRole::Publisher;
        }
        plain
    }

    pub fn may_open(who: Who<'_>, space: &SpaceAccess<'_>) -> bool {
        let who = match who {
            Who::User(subject) if subject.role == ServerRole::Unknown => Who::Anonymous,
            other => other,
        };
        match (space.visibility, who) {
            (Visibility::Public, _) => true,
            (_, Who::Anonymous) => false,
            (Visibility::AllUsers, Who::User(_)) => true,
            (Visibility::Private, Who::User(subject)) => space_role(subject, space).is_some(),
        }
    }

    pub fn may_deploy(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
        at_least(subject, space, SpaceRole::Collaborator)
    }

    pub fn may_change_settings(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
        at_least(subject, space, SpaceRole::Collaborator)
    }

    pub fn may_manage_access(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
        at_least(subject, space, SpaceRole::Owner)
    }

    pub fn may_administer(subject: &Subject) -> bool {
        subject.role == ServerRole::Admin
    }

    pub fn may_create_space(subject: &Subject) -> bool {
        matches!(subject.role, ServerRole::Admin | ServerRole::Publisher)
    }

    /// The copy of `TokenScope::allows`.
    pub fn allows(held: &[TokenScope], needed: Needed, space: Option<&SpaceName>) -> bool {
        held.iter().any(|scope| match (scope, needed) {
            (TokenScope::Admin, _) => true,
            (TokenScope::Read, Needed::Read) => true,
            (TokenScope::Deploy { space: limit }, Needed::Read | Needed::Deploy) => {
                limit.is_none() || limit.as_ref() == space
            }
            (TokenScope::Run { space: limit }, Needed::Read | Needed::Run) => {
                limit.is_none() || limit.as_ref() == space
            }
            _ => false,
        })
    }

    /// The copy of `Principal::allows`: `None` is a sign-in session.
    pub fn allows_credential(
        scopes: Option<&[TokenScope]>,
        needed: Needed,
        space: Option<&SpaceName>,
    ) -> bool {
        match scopes {
            None => true,
            Some(held) => allows(held, needed, space),
        }
    }

    /// The copy of `Principal::may_manage_tokens`.
    pub fn may_manage_tokens(scopes: Option<&[TokenScope]>) -> bool {
        match scopes {
            None => true,
            Some(held) => {
                let without_run: Vec<TokenScope> = held
                    .iter()
                    .filter(|s| !matches!(s, TokenScope::Run { .. }))
                    .cloned()
                    .collect();
                allows(&without_run, Needed::Read, None)
            }
        }
    }
}

/// Section 3 of the design, steps 1 to 6, over the seeded sets, for an
/// account's direct role (no group holds a server role yet).
pub mod reference {
    use crate::access::{SpaceAccess, Subject};
    use openseat_store::model::{AccessRule, Principal, ServerRole};
    use openseat_types::id::{GroupId, UserId};
    use openseat_types::permissions::{Class, Kind, Perm, PermSet, RoleKind, SeededRole, seeded};
    use openseat_types::project::Visibility;

    /// The seeded role with this stored word. A role with none has an empty
    /// set, an empty reach and no every-space role.
    fn server(role: ServerRole) -> Option<&'static SeededRole> {
        match role {
            // A role this release does not know is no seeded role.
            ServerRole::Unknown | ServerRole::Custom(_) => None,
            known => seeded(RoleKind::Server, &known.as_str()),
        }
    }

    fn space_set(key: &str) -> PermSet {
        seeded(RoleKind::Space, key).map_or(PermSet::EMPTY, |r| r.perms)
    }

    const ACCOUNT: PermSet =
        PermSet::of(&[Perm::AccountRead, Perm::AccountEdit, Perm::AccountTokens]);

    /// The permissions of the server role, and the three that every enabled
    /// account holds.
    pub fn server_permissions(role: ServerRole) -> PermSet {
        server(role).map_or(PermSet::EMPTY, |r| r.perms) | ACCOUNT
    }

    fn rules_set(user: UserId, groups: &[GroupId], rules: &[AccessRule]) -> PermSet {
        rules
            .iter()
            .filter(|rule| match rule.principal {
                Principal::User(id) => id == user,
                Principal::Group(id) => groups.contains(&id),
            })
            .fold(PermSet::EMPTY, |all, rule| {
                all | space_set(&rule.role.as_str())
            })
    }

    /// (granted ∩ reach) ∪ every-space.
    pub fn space_permissions(subject: &Subject, space: &SpaceAccess<'_>) -> PermSet {
        let mut granted = rules_set(subject.user_id, &subject.groups, space.rules);
        if space.owner.is_user(subject.user_id) {
            granted = granted | space_set("owner");
        }
        if matches!(space.visibility, Visibility::AllUsers | Visibility::Public) {
            granted = granted | space_set("viewer");
        }
        let role = server(subject.role);
        let reach = role.map_or(PermSet::EMPTY, SeededRole::reach_set);
        let every = role.map_or(PermSet::EMPTY, SeededRole::every_space_set);
        // A signed-in account is never below a visitor (AC4, Notes 19): a
        // role this release does not know still opens a public space.
        (granted & reach) | every | visitor_permissions(space)
    }

    /// What somebody not signed in holds in the space.
    pub fn visitor_permissions(space: &SpaceAccess<'_>) -> PermSet {
        if space.visibility == Visibility::Public {
            PermSet::of(&[Perm::SpaceOpen])
        } else {
            PermSet::EMPTY
        }
    }

    /// What the rules of the space give a user by name, ignoring ownership
    /// and the every-space role, within the reach of the server role.
    pub fn named_permissions(
        user: UserId,
        role: ServerRole,
        groups: &[GroupId],
        rules: &[AccessRule],
    ) -> PermSet {
        let reach = server(role).map_or(PermSet::EMPTY, SeededRole::reach_set);
        rules_set(user, groups, rules) & reach
    }

    /// An account beside a galaxy, by the words of the seeded roles: its
    /// server role, its galaxy roles there (its own and its groups'), and
    /// the roles of the rules of a space of the galaxy that name it.
    pub struct InGalaxy<'a> {
        pub server: ServerRole,
        pub roles: &'a [&'a str],
        /// The key of the role, and whether the rule is bound to the galaxy.
        pub rules: &'a [(&'a str, bool)],
        pub visibility: Visibility,
    }

    fn galaxy_role(key: &str) -> &'static SeededRole {
        seeded(RoleKind::Galaxy, key).expect("a seeded galaxy role")
    }

    /// Step 4a of the galaxies design, asked of one permission at a time.
    pub fn holds_in_the_galaxy(case: &InGalaxy<'_>, perm: Perm) -> bool {
        if perm.kind() != Kind::Galaxy {
            return false;
        }
        if case.server == ServerRole::Admin {
            return true;
        }
        let reach = server(case.server).map_or(PermSet::EMPTY, SeededRole::reach_set);
        let reaches = |key: &str| space_set(key).difference(reach).is_empty();
        case.roles.iter().map(|key| galaxy_role(key)).any(|role| {
            let changes = perm.class() == Class::Change;
            let covered = role.space_role.is_none_or(reaches);
            let creates = perm == Perm::GalaxySpacesCreate;
            role.perms.contains(perm)
                && (!changes || covered)
                && (!creates || reaches("collaborator"))
        })
    }

    /// Steps 5 and 6 for a space of the galaxy, one permission at a time.
    pub fn holds_in_a_space_of_the_galaxy(case: &InGalaxy<'_>, perm: Perm) -> bool {
        let role = server(case.server);
        let reach = role.map_or(PermSet::EMPTY, SeededRole::reach_set);
        let every = role.map_or(PermSet::EMPTY, SeededRole::every_space_set);
        let by_galaxy = case
            .roles
            .iter()
            .filter_map(|key| galaxy_role(key).space_role)
            .any(|key| space_set(key).contains(perm));
        let by_rule = case
            .rules
            .iter()
            .filter(|(_, bound)| !bound || !case.roles.is_empty())
            .any(|(key, _)| space_set(key).contains(perm));
        let open = case.visibility != Visibility::Private && space_set("viewer").contains(perm);
        let visitor = case.visibility == Visibility::Public && perm == Perm::SpaceOpen;
        ((by_galaxy || by_rule || open) && reach.contains(perm)) || every.contains(perm) || visitor
    }
}

/// The cases the comparisons run over.
pub mod grid {
    use crate::access::{SpaceAccess, Subject};
    use openseat_store::model::{AccessRule, Owner, Principal, ServerRole, SpaceRole};
    use openseat_types::api::tokens::TokenScope;
    use openseat_types::id::{GroupId, SpaceId, UserId};
    use openseat_types::project::Visibility;

    /// The space a limited scope names, and another one.
    pub const IN: &str = "sales";
    pub const OTHER: &str = "other";

    pub struct SpaceCase {
        pub owner: Owner,
        pub visibility: Visibility,
        pub rules: Vec<AccessRule>,
    }

    impl SpaceCase {
        pub fn access(&self) -> SpaceAccess<'_> {
            SpaceAccess {
                owner: self.owner,
                visibility: self.visibility,
                rules: &self.rules,
            }
        }
    }

    pub struct Case {
        pub label: String,
        pub subject: Subject,
        pub space: SpaceCase,
    }

    fn rule(space: SpaceId, principal: Principal, role: SpaceRole) -> AccessRule {
        AccessRule {
            created_at: 0,
            space_id: space,
            principal,
            role,
            galaxy_bound: false,
        }
    }

    /// 4 server roles (the three, and one this release does not know), 4 user
    /// rules, 4 group rules, owner or not, and 3 visibilities: 384 cases. Each space also has a rule for another user
    /// and one for a group the subject is not in, which must never count.
    pub fn cases() -> Vec<Case> {
        let grants = [
            None,
            Some(SpaceRole::Viewer),
            Some(SpaceRole::Collaborator),
            Some(SpaceRole::Owner),
        ];
        let mut cases = Vec::new();
        for role in [
            ServerRole::Admin,
            ServerRole::Publisher,
            ServerRole::Viewer,
            ServerRole::Unknown,
        ] {
            for user_rule in grants {
                for group_rule in grants {
                    for owns in [false, true] {
                        for visibility in [
                            Visibility::Private,
                            Visibility::AllUsers,
                            Visibility::Public,
                        ] {
                            let space_id = SpaceId::new();
                            let group = GroupId::new();
                            let subject =
                                Subject::seeded(UserId::new(), role, vec![GroupId::new(), group]);
                            let mut rules = vec![
                                rule(space_id, Principal::User(UserId::new()), SpaceRole::Owner),
                                rule(space_id, Principal::Group(GroupId::new()), SpaceRole::Owner),
                            ];
                            if let Some(r) = user_rule {
                                rules.push(rule(space_id, Principal::User(subject.user_id), r));
                            }
                            if let Some(r) = group_rule {
                                rules.push(rule(space_id, Principal::Group(group), r));
                            }
                            let owner =
                                Owner::User(if owns { subject.user_id } else { UserId::new() });
                            let label = format!(
                                "{role:?} user:{user_rule:?} group:{group_rule:?} owns:{owns} {visibility:?}"
                            );
                            cases.push(Case {
                                label,
                                subject,
                                space: SpaceCase {
                                    owner,
                                    visibility,
                                    rules,
                                },
                            });
                        }
                    }
                }
            }
        }
        cases
    }

    /// `None` (a sign-in session) and every subset of the six words: 65.
    pub fn scope_sets() -> Vec<Option<Vec<TokenScope>>> {
        let words = [
            "read",
            "deploy",
            &format!("deploy:{IN}"),
            "run",
            &format!("run:{IN}"),
            "admin",
        ];
        let mut sets = vec![None];
        for mask in 0..64u32 {
            sets.push(Some(
                (0..6)
                    .filter(|i| mask >> i & 1 == 1)
                    .map(|i| words[i].parse().expect("a scope word"))
                    .collect(),
            ));
        }
        sets
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Principal as Credential;
    use crate::access::{self, SpaceAccess, Who};
    use openseat_store::model::{ServerRole, SpaceRole, User};
    use openseat_types::api::tokens::{Needed, TokenScope};
    use openseat_types::id::{SpaceName, UserId};
    use openseat_types::permissions::{Perm, RoleKind, seeded};

    fn credential(scopes: Option<Vec<TokenScope>>) -> Credential {
        Credential {
            user: User {
                id: UserId::new(),
                created_at: 0,
                updated_at: 0,
                revision: 0,
                name: "ada".to_owned(),
                email: Some("ada@example.test".to_owned()),
                role: ServerRole::Publisher,
                password_hash: None,
                must_change_password: false,
                otp_expires_at: None,
                disabled: false,
                mail_off: false,
                email_verified: true,
            },
            role: ServerRole::Publisher,
            groups: vec![],
            scopes: scopes.map(|words| words.into_iter().map(Into::into).collect()),
            session: None,
            token: None,
            signed_in_at: None,
            login_token: false,
            session_signed_in_at: None,
            session_started_at: None,
            dashboard: None,
            source_addr: None,
            galaxies: std::sync::Arc::default(),
            roles: crate::permissions::RoleSnapshot::seeded(),
        }
    }

    fn names() -> [Option<SpaceName>; 3] {
        [
            None,
            Some(grid::IN.parse().unwrap()),
            Some(grid::OTHER.parse().unwrap()),
        ]
    }

    #[test]
    fn the_seeded_snapshot_evaluates_as_the_reference_for_every_case() {
        let roles = crate::permissions::RoleSnapshot::seeded();
        for case in grid::cases() {
            let (s, a) = (&case.subject, case.space.access());
            let power = roles.power(s.role, &s.groups);
            let l = &case.label;
            assert_eq!(power.server, reference::server_permissions(s.role), "{l}");
            assert_eq!(
                power.in_space(roles.granted(s.user_id, &s.groups, &s.galaxies, &a), &a),
                reference::space_permissions(s, &a),
                "{l}"
            );
            let named = roles.granted_by_name(s.user_id, &s.groups, &s.galaxies, &a) & power.reach;
            assert_eq!(
                named,
                reference::named_permissions(s.user_id, s.role, &s.groups, a.rules),
                "{l}"
            );
        }
    }

    #[test]
    fn my_role_is_todays_for_every_case() {
        for case in grid::cases() {
            let (s, a) = (&case.subject, case.space.access());
            assert_eq!(
                access::my_role(s, &a),
                kept::space_role(s, &a),
                "{}",
                case.label
            );
        }
    }

    #[tokio::test]
    async fn the_snapshot_loaded_from_a_new_store_evaluates_as_the_seeded_one() {
        use crate::permissions::{RoleSnapshot, RoleWatch};
        let hub = crate::testing::hub().await;
        let watch = RoleWatch::new(300_000, false);
        watch.load(&hub.store, 0).await.unwrap();
        let loaded = watch.held();
        assert_eq!(*loaded, *RoleSnapshot::seeded());
        for case in grid::cases() {
            let c = &case.subject;
            let s = access::Subject::new(
                c.user_id,
                c.role,
                c.groups.clone(),
                c.galaxies.clone(),
                loaded.clone(),
            );
            let a = case.space.access();
            let l = &case.label;
            assert_eq!(
                access::space_permissions(&s, &a),
                reference::space_permissions(&s, &a),
                "{l}"
            );
            assert_eq!(
                access::server_permissions(&s),
                reference::server_permissions(s.role),
                "{l}"
            );
            assert_eq!(access::my_role(&s, &a), kept::space_role(&s, &a), "{l}");
        }
    }

    /// Galaxy roles change nothing in a personal space (G-1): the grid again,
    /// by accounts that own two galaxies.
    #[test]
    fn a_galaxy_role_changes_nothing_in_a_personal_space() {
        use openseat_types::id::GalaxyId;
        for case in grid::cases() {
            let a = case.space.access();
            let mut s = case.subject.clone();
            s.galaxies = crate::permissions::held_galaxies(vec![
                (GalaxyId::new(), "owner".to_owned()),
                (GalaxyId::new(), "owner".to_owned()),
            ]);
            let l = &case.label;
            assert_eq!(
                access::space_permissions(&s, &a),
                reference::space_permissions(&s, &a),
                "{l}"
            );
            assert_eq!(
                access::server_permissions(&s),
                reference::server_permissions(s.role),
                "{l}"
            );
            assert_eq!(access::my_role(&s, &a), kept::space_role(&s, &a), "{l}");
            assert_eq!(
                access::named_permissions(&s, &a),
                reference::named_permissions(s.user_id, s.role, &s.groups, a.rules),
                "{l}"
            );
        }
    }

    /// The evaluation in a galaxy and in its spaces against the reference:
    /// 4 server roles, 5 own galaxy roles, 5 of a group, 7 rules and 3
    /// visibilities.
    #[test]
    fn the_evaluation_in_a_galaxy_is_the_reference_for_every_case() {
        use openseat_store::model::{Owner, Principal};
        use openseat_types::id::{GalaxyId, SpaceId};
        use openseat_types::project::Visibility;
        let held = [
            None,
            Some("owner"),
            Some("admin"),
            Some("publisher"),
            Some("member"),
        ];
        let rules = [
            None,
            Some(("viewer", false)),
            Some(("collaborator", false)),
            Some(("owner", false)),
            Some(("viewer", true)),
            Some(("collaborator", true)),
            Some(("owner", true)),
        ];
        let galaxy = GalaxyId::new();
        let mut cases = 0;
        for server in [
            ServerRole::Admin,
            ServerRole::Publisher,
            ServerRole::Viewer,
            ServerRole::Unknown,
        ] {
            for own in held {
                for of_group in held {
                    for (nth, given) in rules.iter().enumerate() {
                        for visibility in [
                            Visibility::Private,
                            Visibility::AllUsers,
                            Visibility::Public,
                        ] {
                            cases += 1;
                            let roles: Vec<&str> = own.into_iter().chain(of_group).collect();
                            let mut s =
                                Subject::seeded(UserId::new(), server, vec![GroupId::new()]);
                            s.galaxies = crate::permissions::held_galaxies(
                                roles
                                    .iter()
                                    .map(|key| (galaxy, (*key).to_owned()))
                                    .chain([(GalaxyId::new(), "owner".to_owned())])
                                    .collect(),
                            );
                            // The rule names the account, or its group.
                            let principal = if nth % 2 == 0 {
                                Principal::User(s.user_id)
                            } else {
                                Principal::Group(s.groups[0])
                            };
                            let rule = |principal, role: &str, galaxy_bound| AccessRule {
                                created_at: 0,
                                space_id: SpaceId::new(),
                                principal,
                                role: SpaceRole::parse(role).unwrap(),
                                galaxy_bound,
                            };
                            let mut stored = vec![
                                rule(Principal::User(UserId::new()), "owner", true),
                                rule(Principal::Group(GroupId::new()), "owner", false),
                            ];
                            stored.extend(given.map(|(role, bound)| rule(principal, role, bound)));
                            let a = SpaceAccess {
                                owner: Owner::Galaxy(galaxy),
                                visibility,
                                rules: &stored,
                            };
                            let named: Vec<(&str, bool)> = given.iter().copied().collect();
                            let case = reference::InGalaxy {
                                server,
                                roles: &roles,
                                rules: &named,
                                visibility,
                            };
                            let in_galaxy = access::galaxy_permissions(&s, galaxy);
                            let in_space = access::space_permissions(&s, &a);
                            for perm in Perm::ALL {
                                let l = format!(
                                    "{server:?} {roles:?} {given:?} {visibility:?} {perm:?}"
                                );
                                assert_eq!(
                                    in_galaxy.contains(perm),
                                    reference::holds_in_the_galaxy(&case, perm),
                                    "in the galaxy: {l}"
                                );
                                assert_eq!(
                                    in_space.contains(perm),
                                    reference::holds_in_a_space_of_the_galaxy(&case, perm),
                                    "in its space: {l}"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 4 * 5 * 5 * 7 * 3);
    }

    #[test]
    fn the_grid_is_the_size_the_plan_names() {
        assert_eq!(grid::cases().len(), 384);
        assert_eq!(grid::scope_sets().len(), 65);
    }

    use crate::access::Subject;
    use openseat_store::model::AccessRule;
    use openseat_types::id::GroupId;
    use openseat_types::permissions::PermSet;

    /// The permission asked of the evaluation, as a check was asked before.
    fn holds(s: &Subject, a: &SpaceAccess<'_>, perm: Perm) -> bool {
        access::space_permissions(s, a).contains(perm)
    }

    fn opens(who: Who<'_>, a: &SpaceAccess<'_>) -> bool {
        match who {
            Who::Anonymous => access::visitor_permissions(a),
            Who::User(s) => access::space_permissions(s, a),
        }
        .contains(Perm::SpaceOpen)
    }

    /// A private space of another account with these rules.
    fn personal(rules: &[AccessRule]) -> SpaceAccess<'_> {
        SpaceAccess {
            owner: openseat_store::model::Owner::User(UserId::new()),
            visibility: openseat_types::project::Visibility::Private,
            rules,
        }
    }

    /// The highest seeded space role whose set the account is named for.
    fn named_highest(
        user: UserId,
        role: ServerRole,
        groups: &[GroupId],
        rules: &[AccessRule],
    ) -> Option<SpaceRole> {
        let s = Subject::seeded(user, role, groups.to_vec());
        let named: PermSet = access::named_permissions(&s, &personal(rules));
        let seeded = crate::permissions::RoleSnapshot::seeded();
        [
            (SpaceRole::Owner, "owner"),
            (SpaceRole::Collaborator, "collaborator"),
            (SpaceRole::Viewer, "viewer"),
        ]
        .into_iter()
        .find(|(_, key)| {
            let set = seeded.space(key).map(|e| e.perms).unwrap();
            !named.is_empty() && named.is_superset(set)
        })
        .map(|(role, _)| role)
    }

    #[test]
    fn the_kept_copies_follow_the_functions_in_use_for_a_role_this_release_does_not_know() {
        for case in grid::cases() {
            for server in [ServerRole::Unknown, ServerRole::Publisher] {
                let mut s = case.subject.clone();
                s.role = server;
                let mut rules = case.space.rules.clone();
                // A rule with a role this release does not know, beside
                // the rules of the case.
                for r in rules.iter_mut().step_by(2) {
                    r.role = SpaceRole::Unknown;
                }
                let a = SpaceAccess {
                    owner: case.space.owner,
                    visibility: case.space.visibility,
                    rules: &rules,
                };
                let l = format!("{server:?} {}", case.label);
                assert_eq!(kept::space_role(&s, &a), access::my_role(&s, &a), "{l}");
                assert_eq!(
                    kept::may_open(Who::User(&s), &a),
                    opens(Who::User(&s), &a),
                    "{l}"
                );
                assert_eq!(
                    kept::may_deploy(&s, &a),
                    holds(&s, &a, Perm::SpaceDeploy),
                    "{l}"
                );
                assert_eq!(
                    kept::may_manage_access(&s, &a),
                    holds(&s, &a, Perm::SpaceAccessManage),
                    "{l}"
                );
                assert_eq!(kept::may_administer(&s), access::holds_admin(&s), "{l}");
                assert_eq!(
                    kept::may_create_space(&s),
                    access::server_permissions(&s).contains(Perm::ServerSpacesCreate),
                    "{l}"
                );
                assert_eq!(
                    kept::named_role(s.user_id, s.role, &s.groups, &rules),
                    named_highest(s.user_id, s.role, &s.groups, &rules),
                    "{l}"
                );
                if server == ServerRole::Unknown {
                    assert_eq!(access::my_role(&s, &a), None, "{l}");
                    // Only the three permissions every enabled account holds
                    // (AC-44): the account still signs in and may read and
                    // edit itself and make its own tokens, but its role
                    // gives nothing more.
                    assert_eq!(reference::server_permissions(server).len(), 3, "{l}");
                }
            }
        }
    }

    /// The legacy words held as entries are asked through the grant and
    /// decide as the old functions did.
    #[test]
    fn words_as_entries_decide_as_the_old_functions() {
        let mut compared = 0;
        for scopes in grid::scope_sets() {
            let principal = credential(scopes.clone());
            let grant = principal.grant();
            for name in names() {
                for needed in [Needed::Read, Needed::Deploy] {
                    // What the word covers, by a permission only it gives.
                    let perm = match needed {
                        Needed::Read => Perm::SpaceOpen,
                        _ => Perm::SpaceAccessManage,
                    };
                    let old = kept::allows_credential(scopes.as_deref(), needed, name.as_ref());
                    let new = grant.covers(name.as_ref()).contains(perm);
                    assert_eq!(new, old, "{scopes:?} {needed:?} {name:?}");
                    compared += 1;
                }
            }
            assert_eq!(
                kept::may_manage_tokens(scopes.as_deref()),
                principal.may_manage_tokens(),
                "{scopes:?}"
            );
        }
        assert_eq!(compared, 65 * 3 * 2);
    }

    /// Checks 6 and 7 of a new token of legacy words against a kept copy of
    /// the loop `make_token` had before entries.
    #[test]
    fn who_may_make_which_word_is_as_before() {
        use crate::token::{ADMIN_SCOPE_REFUSED, require_credential_covers};
        use openseat_types::api::tokens::{Needed, ScopeEntry};
        use openseat_types::{Error, ErrorCode};

        fn before(
            actor: &crate::Principal,
            scope: &TokenScope,
            holds_admin: bool,
        ) -> std::result::Result<(), ErrorCode> {
            let (needed, space) = match scope {
                TokenScope::Read => (Needed::Read, None),
                TokenScope::Deploy { space } => (Needed::Deploy, space.as_ref()),
                TokenScope::Run { space } => (Needed::Run, space.as_ref()),
                TokenScope::Admin => (Needed::Admin, None),
            };
            if !actor.allows(needed, space) {
                return Err(ErrorCode::AuthForbidden);
            }
            if *scope == TokenScope::Admin && !holds_admin {
                return Err(ErrorCode::AuthForbidden);
            }
            Ok(())
        }
        fn now(
            actor: &crate::Principal,
            scope: &TokenScope,
            holds_admin: bool,
        ) -> std::result::Result<(), ErrorCode> {
            let entry = ScopeEntry::from(scope.clone());
            require_credential_covers(actor, &entry, actor.roles.as_ref()).map_err(|e| e.code)?;
            if *scope == TokenScope::Admin && !holds_admin {
                return Err(Error::new(ErrorCode::AuthForbidden, ADMIN_SCOPE_REFUSED).code);
            }
            Ok(())
        }

        let mut words = vec![TokenScope::Read, TokenScope::Admin];
        for space in names() {
            words.push(TokenScope::Deploy {
                space: space.clone(),
            });
            words.push(TokenScope::Run { space });
        }
        let mut compared = 0;
        for scopes in grid::scope_sets() {
            let actor = credential(scopes.clone());
            if !actor.may_manage_tokens() {
                continue;
            }
            for word in &words {
                for holds_admin in [false, true] {
                    assert_eq!(
                        now(&actor, word, holds_admin),
                        before(&actor, word, holds_admin),
                        "{scopes:?} asks {word} {holds_admin}"
                    );
                    compared += 1;
                }
            }
        }
        assert!(compared > 500, "{compared}");
    }

    #[test]
    fn the_kept_copies_decide_as_the_evaluation_in_use() {
        for case in grid::cases() {
            let (s, a) = (&case.subject, case.space.access());
            let l = &case.label;
            assert_eq!(kept::space_role(s, &a), access::my_role(s, &a), "{l}");
            assert_eq!(
                kept::may_open(Who::User(s), &a),
                opens(Who::User(s), &a),
                "{l}"
            );
            assert_eq!(
                kept::may_open(Who::Anonymous, &a),
                opens(Who::Anonymous, &a),
                "{l}"
            );
            assert_eq!(
                kept::may_deploy(s, &a),
                holds(s, &a, Perm::SpaceDeploy),
                "{l}"
            );
            assert_eq!(
                kept::may_change_settings(s, &a),
                holds(s, &a, Perm::SpaceSettingsEdit),
                "{l}"
            );
            assert_eq!(
                kept::may_manage_access(s, &a),
                holds(s, &a, Perm::SpaceAccessManage),
                "{l}"
            );
            assert_eq!(kept::may_administer(s), access::holds_admin(s), "{l}");
            assert_eq!(
                kept::may_create_space(s),
                access::server_permissions(s).contains(Perm::ServerSpacesCreate),
                "{l}"
            );
            // The subject without a fresh sign-in is the old one with the
            // `admin` role taken off, in what it holds.
            let (old, new) = (kept::without_admin_role(s), access::limited(s));
            assert_eq!(
                access::space_permissions(&old, &a),
                access::space_permissions(&new, &a),
                "{l}"
            );
            assert_eq!(
                access::server_permissions(&old),
                access::server_permissions(&new),
                "{l}"
            );
            assert_eq!(access::beyond_limited(s), kept::may_administer(s), "{l}");
            let groups = &s.groups;
            assert_eq!(
                kept::named_role(s.user_id, s.role, groups, &case.space.rules),
                named_highest(s.user_id, s.role, groups, &case.space.rules),
                "{l}"
            );
        }
        for scopes in grid::scope_sets() {
            let principal = credential(scopes.clone());
            for needed in [Needed::Read, Needed::Deploy, Needed::Run, Needed::Admin] {
                for name in names() {
                    assert_eq!(
                        kept::allows_credential(scopes.as_deref(), needed, name.as_ref()),
                        principal.allows(needed, name.as_ref()),
                        "{scopes:?} {needed:?} {name:?}"
                    );
                    if let Some(held) = &scopes {
                        assert_eq!(
                            kept::allows(held, needed, name.as_ref()),
                            TokenScope::allows(held, needed, name.as_ref()),
                            "{scopes:?} {needed:?} {name:?}"
                        );
                    }
                }
            }
            assert_eq!(
                kept::may_manage_tokens(scopes.as_deref()),
                principal.may_manage_tokens(),
                "{scopes:?}"
            );
        }
    }

    #[test]
    fn the_seeded_sets_give_in_every_space_what_the_old_functions_give() {
        use Perm::*;
        for case in grid::cases() {
            // A role this release does not know has no seeded set; what it
            // holds is the next test.
            if case.subject.role == ServerRole::Unknown {
                continue;
            }
            let (s, a) = (&case.subject, case.space.access());
            let p = reference::space_permissions(s, &a);
            let l = &case.label;
            assert_eq!(
                p.contains(SpaceOpen),
                kept::may_open(Who::User(s), &a),
                "{l}"
            );
            assert_eq!(
                p.contains(SpaceRunsRead),
                kept::may_open(Who::User(s), &a),
                "{l}"
            );
            for perm in [
                SpaceDeploy,
                SpaceLogsRead,
                SpaceDeploymentsRead,
                SpaceSettingsRead,
                SpaceOutputsRead,
                SpaceRunsStart,
            ] {
                assert_eq!(p.contains(perm), kept::may_deploy(s, &a), "{l} {perm}");
            }
            for perm in [SpaceSettingsEdit, SpaceScheduleEdit, SpaceSecretsEdit] {
                assert_eq!(
                    p.contains(perm),
                    kept::may_change_settings(s, &a),
                    "{l} {perm}"
                );
            }
            for perm in [
                SpaceAccessRead,
                SpaceAccessManage,
                SpaceAddressesManage,
                SpaceNotificationsManage,
                SpaceDelete,
                // The one permission that is new since (AC-48): today's
                // owners and administrators hold it, nobody else.
                SpaceDeployBinary,
            ] {
                assert_eq!(
                    p.contains(perm),
                    kept::may_manage_access(s, &a),
                    "{l} {perm}"
                );
            }
            assert_eq!(
                reference::visitor_permissions(&a).contains(SpaceOpen),
                kept::may_open(Who::Anonymous, &a),
                "{l}"
            );
        }
    }

    #[test]
    fn the_seeded_server_sets_give_what_the_old_role_checks_give() {
        for case in grid::cases() {
            let s = &case.subject;
            let p = reference::server_permissions(s.role);
            assert_eq!(
                p.contains(Perm::ServerSpacesCreate),
                kept::may_create_space(s),
                "{}",
                case.label
            );
            for perm in Perm::ALL {
                if perm.kind() == openseat_types::permissions::Kind::Server
                    && perm != Perm::ServerSpacesCreate
                {
                    assert_eq!(
                        p.contains(perm),
                        kept::may_administer(s),
                        "{} {perm}",
                        case.label
                    );
                }
            }
            for perm in [Perm::AccountRead, Perm::AccountEdit, Perm::AccountTokens] {
                assert!(p.contains(perm), "{} {perm}", case.label);
            }
        }
    }

    /// A user whose server role this release does not know holds no server
    /// permission but the account's, and in a space holds what a visitor
    /// holds (roles design, AC-44): `space.open` in a public space and
    /// nothing more, and nothing in a space shown to all users or in a
    /// private one. It no longer reads the runs of a public space, which
    /// the interim sets of AC3 gave it. The old functions agree on what is
    /// opened and deployed.
    #[test]
    fn a_role_this_release_does_not_know_holds_what_the_old_functions_give() {
        let account = openseat_types::permissions::PermSet::of(&[
            Perm::AccountRead,
            Perm::AccountEdit,
            Perm::AccountTokens,
        ]);
        for case in grid::cases() {
            if case.subject.role != ServerRole::Unknown {
                continue;
            }
            let (s, a) = (&case.subject, case.space.access());
            let held = access::space_permissions(s, &a);
            let opens = kept::may_open(Who::User(s), &a);
            assert_eq!(held.contains(Perm::SpaceOpen), opens, "{}", case.label);
            assert_eq!(
                held.contains(Perm::SpaceDeploy),
                kept::may_deploy(s, &a),
                "{}",
                case.label
            );
            assert_eq!(access::server_permissions(s), account, "{}", case.label);
            let visitor = if case.space.visibility == openseat_types::project::Visibility::Public {
                openseat_types::permissions::PermSet::of(&[Perm::SpaceOpen])
            } else {
                openseat_types::permissions::PermSet::EMPTY
            };
            assert_eq!(held, visitor, "{}", case.label);
        }
    }

    #[test]
    fn the_permission_sets_in_use_are_the_reference_sets() {
        for case in grid::cases() {
            let (s, a) = (&case.subject, case.space.access());
            assert_eq!(
                access::space_permissions(s, &a),
                reference::space_permissions(s, &a),
                "{}",
                case.label
            );
            assert_eq!(
                access::server_permissions(s),
                reference::server_permissions(s.role),
                "{}",
                case.label
            );
        }
        for role in [
            ServerRole::Viewer,
            ServerRole::Publisher,
            ServerRole::Admin,
            ServerRole::Unknown,
        ] {
            let s = access::Subject::seeded(UserId::new(), role, vec![]);
            assert_eq!(
                access::server_permissions(&s),
                reference::server_permissions(role),
                "{role:?}"
            );
        }
    }

    #[test]
    fn the_mail_lists_name_whom_the_old_rule_names() {
        for case in grid::cases() {
            let s = &case.subject;
            let rules = &case.space.rules;
            let set = reference::named_permissions(s.user_id, s.role, &s.groups, rules);
            let old = kept::named_role(s.user_id, s.role, &s.groups, rules);
            let l = &case.label;
            match old {
                Some(SpaceRole::Collaborator | SpaceRole::Owner) => {
                    assert!(set.contains(Perm::SpaceDeploy), "{l}");
                }
                Some(SpaceRole::Viewer) => {
                    assert!(!set.is_empty() && !set.contains(Perm::SpaceDeploy), "{l}");
                }
                // A role this release does not know is none: `named_role`
                // never answers it.
                None | Some(SpaceRole::Unknown | SpaceRole::Custom(_)) => {
                    assert!(set.is_empty(), "{l}")
                }
            }
        }
    }

    #[test]
    fn the_seeded_server_keys_are_the_words_stored_today() {
        for role in openseat_types::permissions::SEEDED {
            match role.kind {
                RoleKind::Server => {
                    assert_eq!(ServerRole::parse(role.key).unwrap().as_str(), role.key);
                }
                RoleKind::Space => {
                    assert_eq!(SpaceRole::parse(role.key).unwrap().as_str(), role.key);
                }
                // A galaxy role is stored by its key as it stands.
                RoleKind::Galaxy => {}
            }
        }
        for word in ["admin", "publisher", "viewer"] {
            let role = ServerRole::parse(word).unwrap();
            assert!(seeded(RoleKind::Server, &role.as_str()).is_some(), "{word}");
        }
        for word in ["owner", "collaborator", "viewer"] {
            let role = SpaceRole::parse(word).unwrap();
            assert!(seeded(RoleKind::Space, &role.as_str()).is_some(), "{word}");
        }
    }
}
