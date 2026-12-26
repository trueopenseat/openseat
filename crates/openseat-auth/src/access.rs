//! Who may do what: the evaluation of the roles design over the snapshot of
//! the roles a subject carries, and visibility.
//!
//! Every function here is pure: the caller loads the account, its groups
//! and the space's rules, and asks. Token scopes are a separate question,
//! answered by `TokenScope::allows`.

use crate::permissions::{HeldGalaxies, Power, RoleSnapshot};
use openseat_store::model::{AccessRule, Owner, ServerRole, Space, SpaceRole};
use openseat_types::id::{GalaxyId, GroupId, UserId};
use openseat_types::permissions::{Perm, PermSet};
use openseat_types::project::Visibility;
use std::sync::Arc;

pub use crate::permissions::visitor_permissions;

/// An enabled account as the rules see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subject {
    pub user_id: UserId,
    pub role: ServerRole,
    /// The groups the account is a member of.
    pub groups: Vec<GroupId>,
    /// The galaxy roles of the account, its own and its groups' (DL-7).
    pub galaxies: Arc<HeldGalaxies>,
    /// The roles every answer is evaluated from: the snapshot the request
    /// started with.
    pub roles: Arc<RoleSnapshot>,
    /// Whether the account is taken as it would be without a fresh sign-in
    /// (the dashboard's token, section 3 of the design): see [`limited`].
    pub limited: bool,
}

impl Subject {
    /// A subject that is not limited.
    pub fn new(
        user_id: UserId,
        role: ServerRole,
        groups: Vec<GroupId>,
        galaxies: Arc<HeldGalaxies>,
        roles: Arc<RoleSnapshot>,
    ) -> Subject {
        Subject {
            user_id,
            role,
            groups,
            galaxies,
            roles,
            limited: false,
        }
    }

    /// A subject over the seeded roles, a member of no galaxy.
    pub fn seeded(user_id: UserId, role: ServerRole, groups: Vec<GroupId>) -> Subject {
        Subject::new(
            user_id,
            role,
            groups,
            Arc::default(),
            RoleSnapshot::seeded(),
        )
    }
}

/// Who asks.
#[derive(Clone, Copy, Debug)]
pub enum Who<'a> {
    /// Nobody signed in.
    Anonymous,
    User(&'a Subject),
}

/// What decides access to one space.
#[derive(Clone, Copy, Debug)]
pub struct SpaceAccess<'a> {
    pub owner: Owner,
    pub visibility: Visibility,
    /// The rules of this space.
    pub rules: &'a [AccessRule],
}

impl<'a> SpaceAccess<'a> {
    pub fn of(space: &Space, rules: &'a [AccessRule]) -> Self {
        Self {
            owner: space.owner,
            visibility: space.visibility,
            rules,
        }
    }
}

/// What the subject's server roles give it: the power of the snapshot, or
/// its limited form for a subject that is [`limited`].
pub fn power(subject: &Subject) -> Power {
    let power = subject.roles.power(subject.role, &subject.groups);
    if subject.limited {
        power.limited()
    } else {
        power
    }
}

/// The permissions the subject holds in the space (section 3, steps 5 and
/// 6, with what a visitor holds).
pub fn space_permissions(subject: &Subject, space: &SpaceAccess<'_>) -> PermSet {
    space_permissions_with(&power(subject), subject, space)
}

/// [`space_permissions`] as they are when the subject's server roles give it
/// `power`.
pub(crate) fn space_permissions_with(
    power: &Power,
    subject: &Subject,
    space: &SpaceAccess<'_>,
) -> PermSet {
    power.in_space(
        subject
            .roles
            .granted(subject.user_id, &subject.groups, &subject.galaxies, space),
        space,
    )
}

/// The galaxy permissions the subject holds in the galaxy (section 3 of the
/// galaxies design, step 4a).
pub fn galaxy_permissions(subject: &Subject, galaxy: GalaxyId) -> PermSet {
    galaxy_permissions_with(&power(subject), subject, galaxy)
}

/// [`galaxy_permissions`] as they are when the subject's server roles give
/// it `power`. For a list of galaxies, which asks for the power once.
pub fn galaxy_permissions_with(power: &Power, subject: &Subject, galaxy: GalaxyId) -> PermSet {
    subject.roles.galaxy_set(power, &subject.galaxies, galaxy)
}

/// What the galaxy itself gives the subject in its spaces (DL-8): the space
/// roles of its galaxy roles within its reach, and its every-space roles.
/// The same whether the galaxy has a space or not.
pub fn galaxy_space_power(subject: &Subject, galaxy: GalaxyId) -> PermSet {
    galaxy_space_power_with(&power(subject), subject, galaxy)
}

/// [`galaxy_space_power`] as it is when the subject's server roles give it
/// `power`.
pub(crate) fn galaxy_space_power_with(
    power: &Power,
    subject: &Subject,
    galaxy: GalaxyId,
) -> PermSet {
    (subject.roles.galaxy_space_set(&subject.galaxies, galaxy) & power.reach) | power.every_space
}

/// The server permissions the subject holds. Every enabled account holds
/// the three account permissions, whatever its server role.
pub fn server_permissions(subject: &Subject) -> PermSet {
    power(subject).server
}

/// Whether the subject holds `admin`, directly or through a group.
pub fn holds_admin(subject: &Subject) -> bool {
    power(subject).admin
}

/// The subject as it is without a fresh sign-in, for asking what its own
/// access reaches (the dashboard's token needs a fresh sign-in for the
/// rest, DB-25 (3)).
pub fn limited(subject: &Subject) -> Subject {
    Subject {
        limited: true,
        ..subject.clone()
    }
}

/// Whether the subject holds anything beyond its limited power: a
/// permission that comes only from an every-space role, or a server
/// permission but `server.spaces.create`.
pub fn beyond_limited(subject: &Subject) -> bool {
    subject
        .roles
        .power(subject.role, &subject.groups)
        .beyond_limited()
}

/// The highest of the seeded roles `owner`, `collaborator` and `viewer`
/// whose current set, in `roles`, is within `held`. `None` when `held` is
/// empty or no seeded role fits.
fn highest_role(roles: &RoleSnapshot, held: PermSet) -> Option<SpaceRole> {
    if held.is_empty() {
        return None;
    }
    [
        (SpaceRole::Owner, "owner"),
        (SpaceRole::Collaborator, "collaborator"),
        (SpaceRole::Viewer, "viewer"),
    ]
    .into_iter()
    .find(|(_, key)| {
        roles
            .space(key)
            .is_some_and(|entry| !entry.perms.is_empty() && held.is_superset(entry.perms))
    })
    .map(|(role, _)| role)
}

/// The role the subject has in the space (AC-29): with `h` what its
/// ownership and rules give within its reach, and its every-space role,
/// the highest seeded space role whose current set `h` holds. Absent when
/// visibility alone gives access.
pub fn my_role(subject: &Subject, space: &SpaceAccess<'_>) -> Option<SpaceRole> {
    let power = power(subject);
    let given = subject.roles.granted_without_visibility(
        subject.user_id,
        &subject.groups,
        &subject.galaxies,
        space,
    );
    highest_role(&subject.roles, (given & power.reach) | power.every_space)
}

/// What the rules of the space give the subject by name, directly or
/// through its groups, within its reach: no ownership, no visibility, no
/// galaxy role and no every-space role. For the lists of recipients.
pub fn named_permissions(subject: &Subject, space: &SpaceAccess<'_>) -> PermSet {
    subject
        .roles
        .granted_by_name(subject.user_id, &subject.groups, &subject.galaxies, space)
        & power(subject).reach
}

/// The spaces the visitor may see, in the order given. Each space comes
/// with its own rules.
pub fn visible_spaces<'a, I>(who: Who<'_>, spaces: I) -> Vec<&'a Space>
where
    I: IntoIterator<Item = (&'a Space, &'a [AccessRule])>,
{
    spaces
        .into_iter()
        .filter(|(space, rules)| {
            let access = SpaceAccess::of(space, rules);
            match who {
                Who::Anonymous => visitor_permissions(&access),
                Who::User(subject) => space_permissions(subject, &access),
            }
            .contains(Perm::SpaceOpen)
        })
        .map(|(space, _)| space)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::model::Principal;
    use openseat_types::id::SpaceId;

    // What the nine role checks of before the evaluation answered, asked of
    // the evaluation, for the table of this module.

    fn role_in(subject: &Subject, space: &SpaceAccess<'_>) -> Option<SpaceRole> {
        my_role(subject, space)
    }

    fn opens(who: Who<'_>, space: &SpaceAccess<'_>) -> bool {
        match who {
            Who::Anonymous => visitor_permissions(space),
            Who::User(subject) => space_permissions(subject, space),
        }
        .contains(Perm::SpaceOpen)
    }

    fn deploys(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
        space_permissions(subject, space).contains(Perm::SpaceDeploy)
    }

    fn changes_settings(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
        space_permissions(subject, space).contains(Perm::SpaceSettingsEdit)
    }

    fn manages_access(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
        space_permissions(subject, space).contains(Perm::SpaceAccessManage)
    }

    fn administers(subject: &Subject) -> bool {
        holds_admin(subject)
    }

    fn creates_space(subject: &Subject) -> bool {
        server_permissions(subject).contains(Perm::ServerSpacesCreate)
    }

    fn named_highest(
        user: UserId,
        role: ServerRole,
        groups: &[GroupId],
        rules: &[AccessRule],
    ) -> Option<SpaceRole> {
        let subject = Subject::seeded(user, role, groups.to_vec());
        let space = SpaceAccess {
            owner: Owner::User(UserId::new()),
            visibility: Visibility::Private,
            rules,
        };
        highest_role(&subject.roles, named_permissions(&subject, &space))
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Grant {
        None,
        Rule(SpaceRole),
        IsOwner,
    }

    #[derive(Clone, Copy, Debug)]
    enum Via {
        User,
        Group,
    }

    /// The table: the role in the space for every server role and grant.
    const EXPECTED: &[(ServerRole, Grant, Option<SpaceRole>)] = &[
        (ServerRole::Admin, Grant::None, Some(SpaceRole::Owner)),
        (
            ServerRole::Admin,
            Grant::Rule(SpaceRole::Viewer),
            Some(SpaceRole::Owner),
        ),
        (
            ServerRole::Admin,
            Grant::Rule(SpaceRole::Collaborator),
            Some(SpaceRole::Owner),
        ),
        (
            ServerRole::Admin,
            Grant::Rule(SpaceRole::Owner),
            Some(SpaceRole::Owner),
        ),
        (ServerRole::Admin, Grant::IsOwner, Some(SpaceRole::Owner)),
        (ServerRole::Publisher, Grant::None, None),
        (
            ServerRole::Publisher,
            Grant::Rule(SpaceRole::Viewer),
            Some(SpaceRole::Viewer),
        ),
        (
            ServerRole::Publisher,
            Grant::Rule(SpaceRole::Collaborator),
            Some(SpaceRole::Collaborator),
        ),
        (
            ServerRole::Publisher,
            Grant::Rule(SpaceRole::Owner),
            Some(SpaceRole::Owner),
        ),
        (
            ServerRole::Publisher,
            Grant::IsOwner,
            Some(SpaceRole::Owner),
        ),
        (ServerRole::Viewer, Grant::None, None),
        (
            ServerRole::Viewer,
            Grant::Rule(SpaceRole::Viewer),
            Some(SpaceRole::Viewer),
        ),
        (
            ServerRole::Viewer,
            Grant::Rule(SpaceRole::Collaborator),
            Some(SpaceRole::Viewer),
        ),
        (
            ServerRole::Viewer,
            Grant::Rule(SpaceRole::Owner),
            Some(SpaceRole::Viewer),
        ),
        (ServerRole::Viewer, Grant::IsOwner, Some(SpaceRole::Viewer)),
    ];

    fn rule(space: SpaceId, principal: Principal, role: SpaceRole) -> AccessRule {
        AccessRule {
            created_at: 0,
            space_id: space,
            principal,
            role,
            galaxy_bound: false,
        }
    }

    #[test]
    fn every_combination_of_role_grant_and_visibility_decides_as_the_table_says() {
        let space_id = SpaceId::new();
        let group = GroupId::new();
        let mut checked = 0;
        for &(role, grant, expected) in EXPECTED {
            for via in [Via::User, Via::Group] {
                for visibility in [
                    Visibility::Private,
                    Visibility::AllUsers,
                    Visibility::Public,
                ] {
                    let subject = Subject::seeded(UserId::new(), role, vec![GroupId::new(), group]);
                    // Rules for somebody else and for a group the subject
                    // is not in are always present and must never count.
                    let mut rules = vec![
                        rule(space_id, Principal::User(UserId::new()), SpaceRole::Owner),
                        rule(space_id, Principal::Group(GroupId::new()), SpaceRole::Owner),
                    ];
                    if let Grant::Rule(granted) = grant {
                        let principal = match via {
                            Via::User => Principal::User(subject.user_id),
                            Via::Group => Principal::Group(group),
                        };
                        rules.push(rule(space_id, principal, granted));
                    }
                    let owner = Owner::User(if grant == Grant::IsOwner {
                        subject.user_id
                    } else {
                        UserId::new()
                    });
                    let space = SpaceAccess {
                        owner,
                        visibility,
                        rules: &rules,
                    };
                    let case = format!("{role:?} {grant:?} {via:?} {visibility:?}");

                    assert_eq!(role_in(&subject, &space), expected, "{case}");
                    let open = visibility != Visibility::Private || expected.is_some();
                    assert_eq!(opens(Who::User(&subject), &space), open, "{case}");
                    assert_eq!(
                        opens(Who::Anonymous, &space),
                        visibility == Visibility::Public,
                        "{case}"
                    );
                    let collaborator =
                        matches!(expected, Some(SpaceRole::Collaborator | SpaceRole::Owner));
                    assert_eq!(deploys(&subject, &space), collaborator, "{case}");
                    assert_eq!(changes_settings(&subject, &space), collaborator, "{case}");
                    assert_eq!(
                        manages_access(&subject, &space),
                        expected == Some(SpaceRole::Owner),
                        "{case}"
                    );
                    assert_eq!(administers(&subject), role == ServerRole::Admin, "{case}");
                    assert_eq!(
                        creates_space(&subject),
                        role != ServerRole::Viewer,
                        "{case}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 3 * 5 * 2 * 3);
    }

    #[test]
    fn an_unknown_server_role_reaches_no_space_and_may_do_nothing_on_the_server() {
        let space_id = SpaceId::new();
        let group = GroupId::new();
        let mut grants = vec![Grant::None, Grant::IsOwner];
        for role in [SpaceRole::Viewer, SpaceRole::Collaborator, SpaceRole::Owner] {
            grants.push(Grant::Rule(role));
        }
        for grant in grants {
            for via in [Via::User, Via::Group] {
                for visibility in [
                    Visibility::Private,
                    Visibility::AllUsers,
                    Visibility::Public,
                ] {
                    let subject = Subject::seeded(UserId::new(), ServerRole::Unknown, vec![group]);
                    let mut rules = vec![];
                    if let Grant::Rule(granted) = grant {
                        let principal = match via {
                            Via::User => Principal::User(subject.user_id),
                            Via::Group => Principal::Group(group),
                        };
                        rules.push(rule(space_id, principal, granted));
                    }
                    let owner = Owner::User(if grant == Grant::IsOwner {
                        subject.user_id
                    } else {
                        UserId::new()
                    });
                    let space = SpaceAccess {
                        owner,
                        visibility,
                        rules: &rules,
                    };
                    let case = format!("{grant:?} {via:?} {visibility:?}");
                    assert_eq!(role_in(&subject, &space), None, "{case}");
                    assert_eq!(
                        opens(Who::User(&subject), &space),
                        visibility == Visibility::Public,
                        "{case}"
                    );
                    assert!(
                        !deploys(&subject, &space) && !changes_settings(&subject, &space),
                        "{case}"
                    );
                    assert!(!manages_access(&subject, &space), "{case}");
                    assert!(!administers(&subject) && !creates_space(&subject), "{case}");
                    assert_eq!(
                        named_highest(
                            subject.user_id,
                            ServerRole::Unknown,
                            &subject.groups,
                            &rules
                        ),
                        None,
                        "{case}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_rule_with_an_unknown_role_gives_nothing_directly_or_through_a_group() {
        let space_id = SpaceId::new();
        let group = GroupId::new();
        let subject = Subject::seeded(UserId::new(), ServerRole::Publisher, vec![group]);
        let rules = vec![
            rule(
                space_id,
                Principal::User(subject.user_id),
                SpaceRole::Unknown,
            ),
            rule(space_id, Principal::Group(group), SpaceRole::Unknown),
        ];
        let owner = Owner::User(UserId::new());
        let visibility = Visibility::Private;
        let access = SpaceAccess {
            owner,
            visibility,
            rules: &rules,
        };
        assert_eq!(role_in(&subject, &access), None);
        assert!(!opens(Who::User(&subject), &access));
        assert_eq!(
            named_highest(
                subject.user_id,
                ServerRole::Publisher,
                &subject.groups,
                &rules
            ),
            None
        );
        let mut rules = rules;
        rules.push(rule(space_id, Principal::Group(group), SpaceRole::Viewer));
        // One group rule per principal is the store's rule; the function
        // takes the best that it knows.
        let access = SpaceAccess {
            owner,
            visibility,
            rules: &rules,
        };
        assert_eq!(role_in(&subject, &access), Some(SpaceRole::Viewer));
        assert_eq!(
            named_highest(
                subject.user_id,
                ServerRole::Publisher,
                &subject.groups,
                &rules
            ),
            Some(SpaceRole::Viewer)
        );
    }

    #[test]
    fn visibility_never_grants_more_than_opening() {
        let subject = Subject::seeded(UserId::new(), ServerRole::Publisher, vec![]);
        for visibility in [Visibility::AllUsers, Visibility::Public] {
            let space = SpaceAccess {
                owner: Owner::User(UserId::new()),
                visibility,
                rules: &[],
            };
            assert!(opens(Who::User(&subject), &space));
            assert!(!deploys(&subject, &space));
            assert!(!changes_settings(&subject, &space));
            assert!(!manages_access(&subject, &space));
        }
    }

    #[test]
    fn the_highest_of_several_rules_wins() {
        let space_id = SpaceId::new();
        let group = GroupId::new();
        let subject = Subject::seeded(UserId::new(), ServerRole::Publisher, vec![group]);
        let rules = [
            rule(
                space_id,
                Principal::User(subject.user_id),
                SpaceRole::Viewer,
            ),
            rule(space_id, Principal::Group(group), SpaceRole::Collaborator),
        ];
        let space = SpaceAccess {
            owner: Owner::User(UserId::new()),
            visibility: Visibility::Private,
            rules: &rules,
        };
        assert_eq!(role_in(&subject, &space), Some(SpaceRole::Collaborator));
    }

    /// The nine role checks that the evaluation replaced are defined and
    /// called nowhere in the crates: whoever asks what an account may do
    /// asks the evaluation for its permissions. The kept copies of the
    /// oracle (`oracle.rs`) and the port `AccessDecider::may_open` (a
    /// method of its own, never called as `access::may_open`) are the
    /// exceptions.
    #[test]
    fn the_old_role_functions_are_gone() {
        const NAMES: [&str; 9] = [
            "space_role",
            "named_role",
            "may_open",
            "may_deploy",
            "may_change_settings",
            "may_manage_access",
            "may_administer",
            "may_create_space",
            "without_admin_role",
        ];
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut found = Vec::new();
        let mut dirs = vec![];
        for entry in std::fs::read_dir(&crates).unwrap() {
            let src = entry.unwrap().path().join("src");
            if src.is_dir() {
                dirs.push(src);
            }
        }
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let file = path.file_name().unwrap().to_string_lossy().into_owned();
                if path.extension().is_none_or(|e| e != "rs") || file == "oracle.rs" {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // Only what comes before the tests of a file is the file:
                // the tests may name the old words, as this one does.
                let text = text.split("#[cfg(test)]").next().unwrap().to_owned();
                for name in NAMES {
                    let mut patterns = vec![
                        format!("access::{name}("),
                        format!("rules::{name}("),
                        format!("use crate::access::{name}"),
                    ];
                    if name != "may_open" {
                        patterns.push(format!("fn {name}("));
                    }
                    for pattern in patterns {
                        if text.contains(&pattern) {
                            found.push(format!("{}: `{pattern}`", path.display()));
                        }
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "the old role functions are back: {found:#?}"
        );
    }
}
