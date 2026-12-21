//! Who may do what: server roles, the roles of a space, and visibility.
//!
//! Every function here is pure: the caller loads the account, its groups
//! and the space's rules, and asks. Token scopes are a separate question,
//! answered by `TokenScope::allows`.

use openseat_store::model::{AccessRule, Principal, ServerRole, Space, SpaceRole};
use openseat_types::id::{GroupId, UserId};
use openseat_types::permissions::{Kind, Perm, PermSet};
use openseat_types::project::Visibility;

/// An enabled account as the rules see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subject {
    pub user_id: UserId,
    pub role: ServerRole,
    /// The groups the account is a member of.
    pub groups: Vec<GroupId>,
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
    pub owner_id: UserId,
    pub visibility: Visibility,
    /// The rules of this space.
    pub rules: &'a [AccessRule],
}

impl<'a> SpaceAccess<'a> {
    pub fn of(space: &Space, rules: &'a [AccessRule]) -> Self {
        Self {
            owner_id: space.owner_id,
            visibility: space.visibility,
            rules,
        }
    }
}

const fn rank(role: SpaceRole) -> u8 {
    match role {
        SpaceRole::Unknown => 0,
        SpaceRole::Viewer => 1,
        SpaceRole::Collaborator => 2,
        SpaceRole::Owner => 3,
    }
}

/// The role the subject has in the space, from its server role, ownership
/// and the rules that name it or one of its groups. The highest wins.
///
/// An `admin` is an owner everywhere. An account with the server role
/// `viewer` is never more than a viewer of a space, whatever a rule says:
/// that role may only open spaces.
///
/// An account whose server role this release does not know
/// (`ServerRole::Unknown`) has no role in any space, ownership and rules
/// included. A rule whose role is `SpaceRole::Unknown` gives nothing.
pub fn space_role(subject: &Subject, space: &SpaceAccess<'_>) -> Option<SpaceRole> {
    match subject.role {
        ServerRole::Unknown => return None,
        ServerRole::Admin => return Some(SpaceRole::Owner),
        _ => {}
    }
    let owned = (space.owner_id == subject.user_id).then_some(SpaceRole::Owner);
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

/// The role the rules of a space give a user by name, directly or
/// through one of `groups`, ignoring ownership and the `admin` role: what
/// a list of recipients means by a role (C10). An account with the server
/// role `viewer` is never more than a viewer. An account whose server role
/// this release does not know has none, and a rule whose role it does not
/// know is skipped.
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

/// The subject as it would be without the `admin` role, for asking what its
/// own access reaches (the dashboard's token needs a fresh sign-in for the
/// rest, DB-25 (3)). Any other role is left as it is.
pub fn without_admin_role(subject: &Subject) -> Subject {
    let mut plain = subject.clone();
    if plain.role == ServerRole::Admin {
        plain.role = ServerRole::Publisher;
    }
    plain
}

/// Whether the visitor may open the space and see it in lists. An account
/// whose server role this release does not know is a visitor who signed in
/// as none: only a public space opens.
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

/// Whether the subject may upload bundles, deploy, roll back and restart,
/// and read the space's deployments, logs and events.
pub fn may_deploy(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
    at_least(subject, space, SpaceRole::Collaborator)
}

/// Whether the subject may change the space's settings and secrets.
pub fn may_change_settings(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
    at_least(subject, space, SpaceRole::Collaborator)
}

/// Whether the subject may read and change the space's access rules and
/// visibility, and delete the space.
pub fn may_manage_access(subject: &Subject, space: &SpaceAccess<'_>) -> bool {
    at_least(subject, space, SpaceRole::Owner)
}

/// Whether the subject may manage users, groups and others' tokens, and
/// read the server's status.
pub fn may_administer(subject: &Subject) -> bool {
    subject.role == ServerRole::Admin
}

/// Whether the subject may create spaces.
pub fn may_create_space(subject: &Subject) -> bool {
    matches!(subject.role, ServerRole::Admin | ServerRole::Publisher)
}

/// The permissions the subject holds in the space.
///
/// Today's decisions, stated as permissions. Piece AC4 replaces the body
/// with the evaluation of §3 of the roles design; the signature stays.
pub fn space_permissions(subject: &Subject, space: &SpaceAccess<'_>) -> PermSet {
    let mut held = PermSet::EMPTY;
    if may_open(Who::User(subject), space) {
        held = held.union(PermSet::of(&[Perm::SpaceOpen, Perm::SpaceRunsRead]));
    }
    if may_deploy(subject, space) {
        held = held.union(PermSet::of(&[
            Perm::SpaceDeploy,
            Perm::SpaceLogsRead,
            Perm::SpaceDeploymentsRead,
            Perm::SpaceSettingsRead,
            Perm::SpaceOutputsRead,
            Perm::SpaceRunsStart,
        ]));
    }
    if may_change_settings(subject, space) {
        held = held.union(PermSet::of(&[
            Perm::SpaceSettingsEdit,
            Perm::SpaceScheduleEdit,
            Perm::SpaceSecretsEdit,
        ]));
    }
    if may_manage_access(subject, space) {
        held = held.union(PermSet::of(&[
            Perm::SpaceAccessRead,
            Perm::SpaceAccessManage,
            Perm::SpaceAddressesManage,
            Perm::SpaceNotificationsManage,
            Perm::SpaceDelete,
        ]));
    }
    held
}

/// The server permissions the subject holds. Every enabled account holds
/// the three account permissions, whatever its server role.
///
/// Today's decisions, stated as permissions. Piece AC4 replaces the body
/// with the evaluation of §3 of the roles design; the signature stays.
pub fn server_permissions(subject: &Subject) -> PermSet {
    let mut held = PermSet::of(&[Perm::AccountRead, Perm::AccountEdit, Perm::AccountTokens]);
    if may_create_space(subject) {
        held = held.with(Perm::ServerSpacesCreate);
    }
    if may_administer(subject) {
        held = held.union(PermSet::kind(Kind::Server));
    }
    held
}

/// The spaces the visitor may see, in the order given. Each space comes
/// with its own rules.
pub fn visible_spaces<'a, I>(who: Who<'_>, spaces: I) -> Vec<&'a Space>
where
    I: IntoIterator<Item = (&'a Space, &'a [AccessRule])>,
{
    spaces
        .into_iter()
        .filter(|(space, rules)| may_open(who, &SpaceAccess::of(space, rules)))
        .map(|(space, _)| space)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::id::SpaceId;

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
                    let subject = Subject {
                        user_id: UserId::new(),
                        role,
                        groups: vec![GroupId::new(), group],
                    };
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
                    let owner_id = if grant == Grant::IsOwner {
                        subject.user_id
                    } else {
                        UserId::new()
                    };
                    let space = SpaceAccess {
                        owner_id,
                        visibility,
                        rules: &rules,
                    };
                    let case = format!("{role:?} {grant:?} {via:?} {visibility:?}");

                    assert_eq!(space_role(&subject, &space), expected, "{case}");
                    let open = visibility != Visibility::Private || expected.is_some();
                    assert_eq!(may_open(Who::User(&subject), &space), open, "{case}");
                    assert_eq!(
                        may_open(Who::Anonymous, &space),
                        visibility == Visibility::Public,
                        "{case}"
                    );
                    let collaborator =
                        matches!(expected, Some(SpaceRole::Collaborator | SpaceRole::Owner));
                    assert_eq!(may_deploy(&subject, &space), collaborator, "{case}");
                    assert_eq!(
                        may_change_settings(&subject, &space),
                        collaborator,
                        "{case}"
                    );
                    assert_eq!(
                        may_manage_access(&subject, &space),
                        expected == Some(SpaceRole::Owner),
                        "{case}"
                    );
                    assert_eq!(
                        may_administer(&subject),
                        role == ServerRole::Admin,
                        "{case}"
                    );
                    assert_eq!(
                        may_create_space(&subject),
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
                    let subject = Subject {
                        user_id: UserId::new(),
                        role: ServerRole::Unknown,
                        groups: vec![group],
                    };
                    let mut rules = vec![];
                    if let Grant::Rule(granted) = grant {
                        let principal = match via {
                            Via::User => Principal::User(subject.user_id),
                            Via::Group => Principal::Group(group),
                        };
                        rules.push(rule(space_id, principal, granted));
                    }
                    let owner_id = if grant == Grant::IsOwner {
                        subject.user_id
                    } else {
                        UserId::new()
                    };
                    let space = SpaceAccess {
                        owner_id,
                        visibility,
                        rules: &rules,
                    };
                    let case = format!("{grant:?} {via:?} {visibility:?}");
                    assert_eq!(space_role(&subject, &space), None, "{case}");
                    assert_eq!(
                        may_open(Who::User(&subject), &space),
                        visibility == Visibility::Public,
                        "{case}"
                    );
                    assert!(
                        !may_deploy(&subject, &space) && !may_change_settings(&subject, &space),
                        "{case}"
                    );
                    assert!(!may_manage_access(&subject, &space), "{case}");
                    assert!(
                        !may_administer(&subject) && !may_create_space(&subject),
                        "{case}"
                    );
                    assert_eq!(
                        named_role(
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
        let subject = Subject {
            user_id: UserId::new(),
            role: ServerRole::Publisher,
            groups: vec![group],
        };
        let rules = vec![
            rule(
                space_id,
                Principal::User(subject.user_id),
                SpaceRole::Unknown,
            ),
            rule(space_id, Principal::Group(group), SpaceRole::Unknown),
        ];
        let owner_id = UserId::new();
        let visibility = Visibility::Private;
        let access = SpaceAccess {
            owner_id,
            visibility,
            rules: &rules,
        };
        assert_eq!(space_role(&subject, &access), None);
        assert!(!may_open(Who::User(&subject), &access));
        assert_eq!(
            named_role(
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
            owner_id,
            visibility,
            rules: &rules,
        };
        assert_eq!(space_role(&subject, &access), Some(SpaceRole::Viewer));
        assert_eq!(
            named_role(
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
        let subject = Subject {
            user_id: UserId::new(),
            role: ServerRole::Publisher,
            groups: vec![],
        };
        for visibility in [Visibility::AllUsers, Visibility::Public] {
            let space = SpaceAccess {
                owner_id: UserId::new(),
                visibility,
                rules: &[],
            };
            assert!(may_open(Who::User(&subject), &space));
            assert!(!may_deploy(&subject, &space));
            assert!(!may_change_settings(&subject, &space));
            assert!(!may_manage_access(&subject, &space));
        }
    }

    #[test]
    fn the_highest_of_several_rules_wins() {
        let space_id = SpaceId::new();
        let group = GroupId::new();
        let subject = Subject {
            user_id: UserId::new(),
            role: ServerRole::Publisher,
            groups: vec![group],
        };
        let rules = [
            rule(
                space_id,
                Principal::User(subject.user_id),
                SpaceRole::Viewer,
            ),
            rule(space_id, Principal::Group(group), SpaceRole::Collaborator),
        ];
        let space = SpaceAccess {
            owner_id: UserId::new(),
            visibility: Visibility::Private,
            rules: &rules,
        };
        assert_eq!(space_role(&subject, &space), Some(SpaceRole::Collaborator));
    }
}
