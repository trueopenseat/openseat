//! Whether the person who set up following may still deploy with it
//! (stage 3a, C13). Asked before every poll; nothing is asked of the Git
//! service unless every condition holds.
//!
//! | Condition | Otherwise following stops with |
//! | --- | --- |
//! | The account is enabled and has the `collaborator` or `owner` role on the space | `owner_lost_access` |
//! | It has a connection in state `ok` to the source's integration | `connection_missing` |
//! | It signed in, in person, within `sources.follow_max_idle` | `owner_inactive` |
//!
//! The role is the one the access rules give now, as for any request to
//! deploy: ownership, a rule naming the account or one of its groups, or
//! the `admin` role. An account with the server role `viewer` is never
//! more than a viewer.

use crate::access::{self, SpaceAccess, Subject};
use crate::db;
use crate::permissions::{RoleSnapshot, RoleView};
use openseat_store::model::Millis;
use openseat_store::repo::Store;
use openseat_types::Result;
use openseat_types::api::integrations::ConnectionState;
use openseat_types::api::sources::FollowStop;
use openseat_types::permissions::Perm;
use openseat_types::ports::{FollowGuard, FollowedSource, PortFuture};
use std::sync::Arc;

/// [`FollowGuard`] over the Hub's database.
pub struct StoreFollowGuard<S> {
    store: Arc<S>,
    roles: Option<RoleView>,
    /// `sources.follow_max_idle`, in milliseconds.
    max_idle: Millis,
}

impl<S: Store> StoreFollowGuard<S> {
    pub fn new(store: Arc<S>, max_idle: Millis) -> Self {
        Self {
            store,
            max_idle,
            roles: None,
        }
    }

    /// Decides by the snapshot of the roles of `roles`; without it, by the
    /// seeded roles.
    pub fn with_roles(mut self, roles: RoleView) -> Self {
        self.roles = Some(roles);
        self
    }

    async fn check(&self, source: &FollowedSource, now: Millis) -> Result<Option<FollowStop>> {
        let store = &self.store;
        let Some(space) = store.space(source.space).await.map_err(db)? else {
            return Ok(Some(FollowStop::OwnerLostAccess));
        };
        let user = store.user(source.owner).await.map_err(db)?;
        let Some(user) = user.filter(|u| !u.disabled) else {
            return Ok(Some(FollowStop::OwnerLostAccess));
        };
        let groups = store
            .list_groups_of_user(user.id)
            .await
            .map_err(db)?
            .into_iter()
            .map(|g| g.id)
            .collect();
        // Roles that cannot be used are no verdict on the owner: the error
        // is tried again, and the source is not given up.
        let roles = match &self.roles {
            Some(view) => view.snapshot()?,
            None => RoleSnapshot::seeded(),
        };
        let subject = Subject::new(user.id, user.role, groups, roles);
        let rules = store.list_access_rules(space.id).await.map_err(db)?;
        let held = access::space_permissions(&subject, &SpaceAccess::of(&space, &rules));
        if !held.contains(Perm::SpaceDeploy) {
            return Ok(Some(FollowStop::OwnerLostAccess));
        }
        let connected = store
            .connection(user.id, source.integration)
            .await
            .map_err(db)?
            .is_some_and(|c| c.state == ConnectionState::Ok);
        if !connected {
            return Ok(Some(FollowStop::ConnectionMissing));
        }
        // No sign-in recorded is no sign-in: following is turned on only
        // after one, which records it.
        let recent = store
            .last_sign_in(user.id)
            .await
            .map_err(db)?
            .is_some_and(|at| now.saturating_sub(at) <= self.max_idle);
        if !recent {
            return Ok(Some(FollowStop::OwnerInactive));
        }
        Ok(None)
    }
}

impl<S: Store> FollowGuard for StoreFollowGuard<S> {
    fn owner_can_deploy<'a>(
        &'a self,
        source: &'a FollowedSource,
        now: i64,
    ) -> PortFuture<'a, Result<Option<FollowStop>>> {
        Box::pin(self.check(source, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use openseat_store::model::{
        Connection, Integration, Principal as RulePrincipal, SealedTokens, ServerRole, SpaceRole,
    };
    use openseat_store::repo::{IntegrationRepo, UserRepo};
    use openseat_types::api::integrations::{IntegrationKind, Template};
    use openseat_types::id::{ConnectionId, IntegrationId};
    use openseat_types::project::Visibility;

    const DAY: Millis = 86_400_000;

    fn integration() -> Integration {
        Integration {
            id: IntegrationId::new(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            name: "github".into(),
            display_name: "GitHub".into(),
            template: Template::Github,
            kind: IntegrationKind::User,
            base_url: None,
            endpoints: None,
            client_id: "id".into(),
            client_secret_key_id: "k".into(),
            client_secret_ciphertext: vec![1],
            scopes: vec!["repo".into()],
        }
    }

    fn connection(user: openseat_types::id::UserId, integration: &Integration) -> Connection {
        Connection {
            id: ConnectionId::new(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            user_id: user,
            integration_id: integration.id,
            account_id: "1".into(),
            account_name: "octo".into(),
            tokens: SealedTokens {
                key_id: "k".into(),
                access_ciphertext: vec![1],
                refresh_ciphertext: None,
                access_expires_at: None,
            },
            granted_scopes: vec!["repo".into()],
            state: ConnectionState::Ok,
            generation: 1,
            connected_at: 0,
        }
    }

    #[tokio::test]
    async fn each_condition_stops_following_with_its_own_reason() {
        let hub = hub().await;
        let owner = hub.user("olga", ServerRole::Publisher).await;
        let carl = hub.user("carl", ServerRole::Publisher).await;
        let space = hub.space("report", &owner, Visibility::Private).await;
        hub.grant(
            &space,
            RulePrincipal::User(carl.id),
            SpaceRole::Collaborator,
        )
        .await;
        let github = integration();
        hub.store.insert_integration(&github).await.unwrap();
        hub.store
            .put_connection(&connection(carl.id, &github))
            .await
            .unwrap();
        let now = 1_000 * DAY;
        hub.store.record_sign_in(carl.id, now - DAY).await.unwrap();
        let guard = StoreFollowGuard::new(Arc::new(hub.store.clone()), 90 * DAY);
        let source = FollowedSource {
            space: space.id,
            owner: carl.id,
            integration: github.id,
            repository: "acme/reports".into(),
            git_ref: "main".into(),
            path: ".".into(),
        };
        let ask = |at| guard.owner_can_deploy(&source, at);
        assert_eq!(ask(now).await.unwrap(), None);

        // Idle for longer than allowed.
        assert_eq!(
            ask(now + 90 * DAY).await.unwrap(),
            Some(FollowStop::OwnerInactive)
        );

        // Without a working connection.
        let mut broken = hub
            .store
            .connection(carl.id, github.id)
            .await
            .unwrap()
            .unwrap();
        broken.state = ConnectionState::Broken;
        hub.store.put_connection(&broken).await.unwrap();
        assert_eq!(ask(now).await.unwrap(), Some(FollowStop::ConnectionMissing));
        let mut fixed = hub
            .store
            .connection(carl.id, github.id)
            .await
            .unwrap()
            .unwrap();
        fixed.state = ConnectionState::Ok;
        hub.store.put_connection(&fixed).await.unwrap();
        assert_eq!(ask(now).await.unwrap(), None);

        // Made a viewer: no longer deploys.
        hub.grant(&space, RulePrincipal::User(carl.id), SpaceRole::Viewer)
            .await;
        assert_eq!(ask(now).await.unwrap(), Some(FollowStop::OwnerLostAccess));
        hub.grant(
            &space,
            RulePrincipal::User(carl.id),
            SpaceRole::Collaborator,
        )
        .await;
        assert_eq!(ask(now).await.unwrap(), None);

        // Disabled.
        let mut off = hub.store.user(carl.id).await.unwrap().unwrap();
        off.disabled = true;
        hub.store.update_user(&off).await.unwrap();
        assert_eq!(ask(now).await.unwrap(), Some(FollowStop::OwnerLostAccess));

        // A user who never signed in since the upgrade.
        let olga_source = FollowedSource {
            owner: owner.id,
            ..source.clone()
        };
        hub.store
            .put_connection(&connection(owner.id, &github))
            .await
            .unwrap();
        assert_eq!(
            guard.owner_can_deploy(&olga_source, now).await.unwrap(),
            Some(FollowStop::OwnerInactive)
        );
    }

    #[tokio::test]
    async fn an_owner_whose_role_this_release_does_not_know_stops_following() {
        use openseat_store::testing_roles::{self, KeyAt};
        let hub = hub().await;
        let owner = hub.user("olga", ServerRole::Publisher).await;
        let space = hub.space("report", &owner, Visibility::Private).await;
        let github = integration();
        hub.store.insert_integration(&github).await.unwrap();
        hub.store
            .put_connection(&connection(owner.id, &github))
            .await
            .unwrap();
        let now = 1_000 * DAY;
        hub.store.record_sign_in(owner.id, now - DAY).await.unwrap();
        let guard = StoreFollowGuard::new(Arc::new(hub.store.clone()), 90 * DAY);
        let source = FollowedSource {
            space: space.id,
            owner: owner.id,
            integration: github.id,
            repository: "acme/reports".into(),
            git_ref: "main".into(),
            path: ".".into(),
        };
        let ask = |at| guard.owner_can_deploy(&source, at);
        assert_eq!(ask(now).await.unwrap(), None);
        // A newer release gave olga a role this one does not know.
        testing_roles::write_key(
            &hub.store,
            KeyAt::User(owner.id),
            "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a61",
        )
        .await
        .unwrap();
        assert_eq!(ask(now).await.unwrap(), Some(FollowStop::OwnerLostAccess));
    }

    #[tokio::test]
    async fn signing_in_with_a_password_is_recorded() {
        let hub = hub().await;
        let alice = hub.user("alice", ServerRole::Publisher).await;
        assert_eq!(hub.store.last_sign_in(alice.id).await.unwrap(), None);
        hub.sign_in("alice").await;
        assert_eq!(
            hub.store.last_sign_in(alice.id).await.unwrap(),
            Some(hub.now())
        );
    }

    #[tokio::test]
    async fn roles_that_cannot_be_used_are_an_error_to_try_again_not_a_reason_to_stop() {
        use crate::permissions::{RoleView, RoleWatch};
        let hub = hub().await;
        let owner = hub.user("olga", ServerRole::Publisher).await;
        let space = hub.space("report", &owner, Visibility::Private).await;
        let github = integration();
        hub.store.insert_integration(&github).await.unwrap();
        let view = RoleView::new(Arc::new(RoleWatch::new(60_000, false)), hub.clock.clone());
        let guard = StoreFollowGuard::new(Arc::new(hub.store.clone()), 90 * DAY).with_roles(view);
        let source = FollowedSource {
            space: space.id,
            owner: owner.id,
            integration: github.id,
            repository: "acme/reports".into(),
            git_ref: "main".into(),
            path: ".".into(),
        };
        let err = guard
            .owner_can_deploy(&source, 1_000 * DAY)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            openseat_types::ErrorCode::StorageDatabaseUnavailable
        );
    }
}
