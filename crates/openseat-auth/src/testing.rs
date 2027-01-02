//! What the tests share: a Hub over a real database and real keys in a
//! temporary directory, with a clock the test moves.

use crate::cache::{AccessSource, StoreSource};
use crate::local::HashParams;
use crate::session::{Authorized, SignIn};
use crate::{Auth, AuthConfig, Clock, Principal, SpaceOrigins};
use openseat_secrets::Keys;
use openseat_store::HubStore;
use openseat_store::model::{
    AccessRule, Address, ContentSession, Group, Millis, Owner, Principal as RulePrincipal,
    ServerRole, Session, Space, SpaceKind, SpaceRole, Token, User,
};
use openseat_store::repo::{
    AccessRepo, AddressRepo, GroupRepo, SpaceRepo, StoreError, StoreResult, UserRepo,
};
use openseat_store::testing_faults::Faulty;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::meta::Addressing;
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{AddressId, GalaxyId, GroupId, SessionId, SpaceId, TokenId, UserId};
use openseat_types::ports::{AuthCode, ContentSessionValue, Place, ReturnPath, Signer, StateValue};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// 2026-01-01T00:00:00Z.
pub const T0: Millis = 1_767_225_600_000;
pub const PASSWORD: &str = "correct horse battery";

pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn advance(&self, by: Millis) {
        self.0.fetch_add(by, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Millis {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
pub struct Recorder(Mutex<Vec<Event>>);

impl Recorder {
    pub fn kinds(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.kind.clone())
            .collect()
    }

    /// The details of the events of one kind, in order.
    pub fn details(&self, kind: &str) -> Vec<serde_json::Value> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.detail.clone())
            .collect()
    }

    pub fn count(&self, kind: &str) -> usize {
        self.kinds().iter().filter(|k| *k == kind).count()
    }

    /// Everything recorded, as the text that would be stored.
    pub fn text(&self) -> String {
        serde_json::to_string(&*self.0.lock().unwrap()).unwrap()
    }
}

impl EventSink for Recorder {
    fn record(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

pub struct Hub {
    pub auth: Auth<HubStore>,
    /// SQLite, or Postgres when `OPENSEAT_TEST_POSTGRES` names a server.
    pub store: HubStore,
    pub clock: Arc<ManualClock>,
    pub events: Arc<Recorder>,
    pub signer: Arc<dyn Signer>,
    dir: Arc<tempfile::TempDir>,
}

pub fn addr(text: &str) -> IpAddr {
    text.parse().unwrap()
}

pub fn config() -> AuthConfig {
    let mut config = AuthConfig::new(
        "https://hub.example.com",
        SpaceOrigins {
            scheme: "https".into(),
            addressing: Addressing::Subdomain {
                domain: "example-apps.com".into(),
            },
            port: None,
            domain_port: None,
        },
    );
    // The real cost would make the tests take minutes.
    config.hash = HashParams {
        memory_kib: 8,
        iterations: 1,
        lanes: 1,
    };
    config
}

pub async fn hub() -> Hub {
    hub_with(config()).await
}

/// A Hub with one `oidc` provider, `corp`, that creates every account and
/// gives them the role named `default_role`.
pub async fn hub_with_provider(default_role: &str) -> Hub {
    hub_with_provider_groups(default_role, serde_json::json!({})).await
}

/// [`hub_with_provider`], with this `group_map`.
pub async fn hub_with_provider_groups(default_role: &str, map: serde_json::Value) -> Hub {
    hub_with(config_with_provider(default_role, map)).await
}

/// [`config`], with the provider `corp` and this `group_map`.
pub fn config_with_provider(default_role: &str, map: serde_json::Value) -> AuthConfig {
    let config: openseat_types::config::ProviderConfig =
        serde_json::from_value(serde_json::json!({
            "id": "corp", "name": "Example Corp", "type": "oidc",
            "issuer": "https://idp.example.test", "client_id": "hub",
            "client_secret_file": "/nonexistent",
            "create_accounts": "always", "default_role": default_role,
            "group_map": map,
        }))
        .unwrap();
    let mut auth = self::config();
    auth.providers.push(crate::provider::ProviderSetup {
        config,
        client_secret: Ok("secret".to_owned()),
        metadata: None,
    });
    auth
}

pub async fn hub_with(config: AuthConfig) -> Hub {
    let dir = tempfile::tempdir().unwrap();
    let store = openseat_store::testing_postgres::store_at(&dir.path().join("hub.db"), T0).await;
    let keys = Keys::load_or_create(&dir.path().join("keys")).unwrap();
    let signer: Arc<dyn Signer> = Arc::new(keys.signer());
    let clock = Arc::new(ManualClock(AtomicI64::new(T0)));
    let events = Arc::new(Recorder::default());
    let auth = Auth::new(
        store.clone(),
        Arc::clone(&signer),
        keys.sealer(),
        events.clone(),
        clock.clone(),
        config,
    )
    .unwrap();
    auth.load_roles().await.unwrap();
    Hub {
        auth,
        store,
        clock,
        events,
        signer,
        dir: Arc::new(dir),
    }
}

impl Hub {
    pub fn now(&self) -> Millis {
        self.clock.now()
    }

    /// Another `Auth` over the same store, with its own cache and its own
    /// watch of the roles, as a second member of a cluster has.
    pub async fn second_member(&self) -> Hub {
        let keys = Keys::load_or_create(&self.dir.path().join("keys")).unwrap();
        let events = Arc::new(Recorder::default());
        let auth = Auth::new(
            self.store.clone(),
            Arc::clone(&self.signer),
            keys.sealer(),
            events.clone(),
            self.clock.clone(),
            config(),
        )
        .unwrap();
        auth.load_roles().await.unwrap();
        Hub {
            auth,
            store: self.store.clone(),
            clock: Arc::clone(&self.clock),
            events,
            signer: Arc::clone(&self.signer),
            dir: Arc::clone(&self.dir),
        }
    }

    /// Another `Auth` over the same database through a store whose calls
    /// can be held and whose answers can be lost.
    pub async fn faulty(&self) -> (Auth<Faulty>, Faulty) {
        self.faulty_with(config()).await
    }

    /// [`Hub::faulty`], with this configuration.
    pub async fn faulty_with(&self, config: AuthConfig) -> (Auth<Faulty>, Faulty) {
        let keys = Keys::load_or_create(&self.dir.path().join("keys")).unwrap();
        let store = Faulty::new(self.store.clone());
        let auth = Auth::new(
            store.clone(),
            Arc::clone(&self.signer),
            keys.sealer(),
            self.events.clone(),
            self.clock.clone(),
            config,
        )
        .unwrap();
        auth.load_roles().await.unwrap();
        (auth, store)
    }

    /// A live member of the release with this serial, named `old-node`: a
    /// node that has joined and not ended. Its id is answered; end it with
    /// `leave_member`.
    pub async fn member_of_release(&self, serial: u32) -> openseat_store::model::NodeId {
        self.member_with(serial, &[]).await
    }

    /// [`Hub::member_of_release`] with fingerprints of these items.
    pub async fn member_with(&self, serial: u32, items: &[&str]) -> openseat_store::model::NodeId {
        use openseat_store::model::{HostMark, JoinRule, Joined, NewMember, NodeId, Release};
        use openseat_store::repo::MemberRepo;
        let id = NodeId("old-node-id".to_owned());
        let joined = self
            .store
            .join_member(
                &NewMember {
                    id: id.clone(),
                    name: "old-node".to_owned(),
                    release: Release {
                        text: "test".to_owned(),
                        serial,
                    },
                    platform: "test".to_owned(),
                    fingerprints: items
                        .iter()
                        .map(|item| ((*item).to_owned(), "test".to_owned()))
                        .collect(),
                    host: HostMark {
                        boot_id: "test".to_owned(),
                        lock_dev: 0,
                        lock_ino: 0,
                        pid: std::process::id(),
                        process_started: 0,
                    },
                    proof: "test".to_owned(),
                },
                &JoinRule {
                    node_timeout: std::time::Duration::from_secs(30),
                    succeeds: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
        id
    }

    /// An account whose password is [`PASSWORD`].
    pub async fn user(&self, name: &str, role: ServerRole) -> User {
        let user = User {
            id: UserId::new(),
            created_at: self.now(),
            updated_at: self.now(),
            revision: 1,
            name: name.to_owned(),
            email: None,
            role,
            password_hash: Some(self.auth.inner.hasher.hash(PASSWORD).unwrap()),
            must_change_password: false,
            otp_expires_at: None,
            disabled: false,
            mail_off: false,
            email_verified: true,
        };
        self.store.insert_user(&user).await.unwrap();
        user
    }

    pub async fn group(&self, name: &str, members: &[&User]) -> Group {
        let group = Group {
            id: GroupId::new(),
            created_at: self.now(),
            updated_at: self.now(),
            revision: 1,
            name: name.to_owned(),
            source: openseat_store::model::LOCAL_SOURCE.to_owned(),
        };
        self.store.insert_group(&group).await.unwrap();
        for member in members {
            self.store
                .add_group_member(group.id, member.id, self.now())
                .await
                .unwrap();
        }
        group
    }

    pub async fn space(&self, name: &str, owner: &User, visibility: Visibility) -> Space {
        let space = Space {
            id: SpaceId::new(),
            created_at: self.now(),
            updated_at: self.now(),
            revision: 1,
            name: name.parse().unwrap(),
            content_type: "fastapi".to_owned(),
            kind: SpaceKind::Service,
            title: None,
            owner: Owner::User(owner.id),
            visibility,
            settings: SpaceSettings::default(),
            active_version_id: None,
            secrets_revision: 0,
            node_id: "node-1".to_owned(),
            external: None,
            backend: None,
        };
        self.store.insert_space(&space).await.unwrap();
        space
    }

    /// The space at the address made from its name.
    pub async fn at(&self, space: &Space) -> Place {
        self.at_address(space, space.name.as_str()).await
    }

    /// The space at one of its addresses.
    pub async fn at_address(&self, space: &Space, value: &str) -> Place {
        let address = self
            .store
            .address_by_value(value)
            .await
            .unwrap()
            .expect("the address exists");
        assert_eq!(address.space_id, space.id);
        Place {
            space_id: space.id,
            address_id: address.id,
        }
    }

    /// Adds an alias to the space.
    pub async fn alias(&self, space: &Space, value: &str) -> Place {
        let alias = Address {
            id: AddressId::new(),
            created_at: self.now(),
            updated_at: self.now(),
            revision: 1,
            space_id: space.id,
            kind: AddressKind::Alias,
            value: value.parse().unwrap(),
            is_primary: false,
        };
        self.store.insert_address(&alias, 5).await.unwrap();
        Place {
            space_id: space.id,
            address_id: alias.id,
        }
    }

    /// Attaches a custom domain to the space.
    pub async fn domain(&self, space: &Space, value: &str) -> Place {
        let domain = Address {
            id: AddressId::new(),
            created_at: self.now(),
            updated_at: self.now(),
            revision: 1,
            space_id: space.id,
            kind: AddressKind::Domain,
            value: value.to_owned(),
            is_primary: false,
        };
        self.store.insert_address(&domain, 3).await.unwrap();
        Place {
            space_id: space.id,
            address_id: domain.id,
        }
    }

    pub async fn grant(&self, space: &Space, principal: RulePrincipal, role: SpaceRole) {
        self.store
            .put_access_rule(&AccessRule {
                created_at: self.now(),
                space_id: space.id,
                principal,
                role,
                galaxy_bound: false,
            })
            .await
            .unwrap();
    }

    pub async fn sign_in(&self, name: &str) -> SignIn {
        self.auth
            .sign_in(name, PASSWORD, addr("192.0.2.1"))
            .await
            .unwrap()
    }

    /// The principal of a new sign-in session of the user.
    pub async fn principal(&self, user: &User) -> Principal {
        let signed_in = self.sign_in(&user.name).await;
        self.auth
            .authenticate_session(&signed_in.value, Some(addr("192.0.2.1")))
            .await
            .unwrap()
    }

    /// Runs the first two steps of the content-session flow and returns
    /// the state and the code of the redirect to the space.
    pub async fn code_for(
        &self,
        signed_in: &SignIn,
        space: &Space,
        path: &str,
    ) -> (StateValue, AuthCode) {
        let start = self
            .auth
            .begin_content_session(self.at(space).await, &ReturnPath::new(path).unwrap());
        let outcome = self
            .auth
            .authorize(Some(&signed_in.value), space.id, &start.state)
            .await
            .unwrap();
        let url = match outcome {
            Authorized::Redirect(url) => url,
            // `host` mode: the code is in the Hub's form.
            Authorized::Post { code, state, .. } => return (state, code),
            other => panic!("expected a code, got {other:?}"),
        };
        let query = url.as_str().split_once('?').unwrap().1;
        let code = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("code="))
            .unwrap();
        (start.state, AuthCode::new(code))
    }

    /// Runs the whole flow.
    pub async fn content_session(&self, signed_in: &SignIn, space: &Space) -> ContentSessionValue {
        let (state, code) = self.code_for(signed_in, space, "/").await;
        if self.auth.inner.config.space_origins.host_wide_sessions() {
            return self
                .auth
                .finish_host_session(&code, &state)
                .await
                .unwrap()
                .session;
        }
        self.auth
            .finish_content_session(self.at(space).await, &code, &state)
            .await
            .unwrap()
            .session
    }
}

/// A source in front of the store that fails while `down` is set, and
/// counts what it is asked.
pub struct Flaky {
    pub inner: StoreSource<HubStore>,
    pub down: Arc<AtomicBool>,
    pub reads: Arc<AtomicUsize>,
    pub token_touches: Arc<AtomicUsize>,
}

impl Flaky {
    pub fn new(store: &HubStore) -> Self {
        Self {
            inner: StoreSource(store.clone()),
            down: Arc::default(),
            reads: Arc::default(),
            token_touches: Arc::default(),
        }
    }

    fn check(&self) -> StoreResult<()> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            Err(StoreError::Unavailable("switched off by the test".into()))
        } else {
            Ok(())
        }
    }
}

impl AccessSource for Flaky {
    async fn content_session_by_hash(&self, hash: &str) -> StoreResult<Option<ContentSession>> {
        self.check()?;
        self.inner.content_session_by_hash(hash).await
    }
    async fn session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        self.check()?;
        self.inner.session(id).await
    }
    async fn touch_session(&self, id: SessionId, seen: Millis, expires: Millis) -> StoreResult<()> {
        self.check()?;
        self.inner.touch_session(id, seen, expires).await
    }
    async fn token_by_hash(&self, hash: &str) -> StoreResult<Option<Token>> {
        self.check()?;
        self.inner.token_by_hash(hash).await
    }
    async fn touch_token(&self, id: TokenId, now: Millis) -> StoreResult<()> {
        self.token_touches.fetch_add(1, Ordering::SeqCst);
        self.check()?;
        self.inner.touch_token(id, now).await
    }
    async fn user(&self, id: UserId) -> StoreResult<Option<User>> {
        self.check()?;
        self.inner.user(id).await
    }
    async fn groups_of_user(&self, id: UserId) -> StoreResult<Vec<Group>> {
        self.check()?;
        self.inner.groups_of_user(id).await
    }
    async fn galaxy_roles_of_user(&self, id: UserId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.check()?;
        self.inner.galaxy_roles_of_user(id).await
    }
    async fn space(&self, id: SpaceId) -> StoreResult<Option<Space>> {
        self.check()?;
        self.inner.space(id).await
    }
    async fn access_rules(&self, space: SpaceId) -> StoreResult<Vec<AccessRule>> {
        self.check()?;
        self.inner.access_rules(space).await
    }
}
