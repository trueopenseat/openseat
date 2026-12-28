//! Interfaces that one crate implements for another. The `openseat-hub`
//! binary passes the implementation in, so that neither crate depends on the
//! other.

/// One file of a bundle or of a project directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Relative to the root, with `/` as separator.
    pub path: String,
    pub size: u64,
    /// The permission bits.
    pub mode: u32,
}

/// What a content type may learn about a bundle: its file list and the
/// content of small files. Implemented over an unpacked bundle by the
/// deployer, and over the file list `openseat init` sends by the detect
/// request.
pub trait BundleFacts: Send + Sync {
    fn files(&self) -> &[FileEntry];

    /// The content of a file, or `None` if it is absent, larger than
    /// `max_bytes`, or was not sent.
    fn read(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>>;

    /// The directory the facts are read from, where they are those of an
    /// unpacked bundle on disk. Another process of the Hub can then read
    /// the same facts itself. `None` for facts that exist in memory only.
    fn directory(&self) -> Option<&std::path::Path> {
        None
    }

    /// Whether whoever asked about these facts no longer waits for the
    /// answer: a deployment that was cancelled or ran out of time. Work
    /// that takes long, like a process started to evaluate a definition
    /// with these facts, may be stopped then; its answer goes nowhere.
    fn given_up(&self) -> bool {
        false
    }
}

/// Signs and verifies short texts with the Hub's signing key: routing values
/// and identity tokens. Implemented by `openseat-secrets`.
pub trait Signer: Send + Sync {
    /// Returns the payload with its signature, as text safe for a cookie or
    /// a header.
    fn sign(&self, purpose: SignPurpose, payload: &[u8]) -> String;

    /// Returns the payload if `signed` carries a valid signature for the
    /// same purpose. A value signed for one purpose never verifies for
    /// another.
    fn verify(&self, purpose: SignPurpose, signed: &str) -> Option<Vec<u8>>;
}

/// What a signed value is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignPurpose {
    /// The routing cookie that keeps a session on its instance.
    Routing,
    /// The identity token an instance receives with a request.
    Identity,
    /// The `state` of a content-session flow.
    State,
}

impl SignPurpose {
    /// The text mixed into the signature.
    pub const fn label(self) -> &'static str {
        match self {
            SignPurpose::Routing => "openseat.routing.v1",
            SignPurpose::Identity => "openseat.identity.v1",
            SignPurpose::State => "openseat.state.v1",
        }
    }
}

// ---------------------------------------------------------------------------
// Access: implemented by `openseat-auth`, used by `openseat-proxy`.

use crate::error::Result;
use crate::id::{AddressId, ContentSessionId, SpaceId, TokenId, UserId};
use std::fmt;
use std::future::Future;
use std::pin::Pin;

/// The future a port method returns: boxed, so that the port can be used as
/// `Arc<dyn AccessDecider>`.
pub type PortFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

macro_rules! secret_text {
    ($( $(#[$doc:meta])* $name:ident; )*) => { $(
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// The value itself. Do not log it.
            pub fn expose(&self) -> &str {
                &self.0
            }
        }

        // The value is a credential and must not reach a log.
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    )* };
}

secret_text! {
    /// The value of the content-session cookie, as the browser sent it.
    ContentSessionValue;
    /// A Hub token from the `Authorization` header, as the client sent it.
    TokenValue;
    /// The signed `state` of a content-session flow: it goes into the
    /// redirect to the Hub host and into the state cookie.
    StateValue;
    /// The one-time code the Hub host hands back to a space's callback.
    AuthCode;
}

/// Where on the space's own host a browser returns to after the
/// content-session flow: a path, with its query.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReturnPath(String);

impl ReturnPath {
    /// The longest path kept; a longer one returns to `/`.
    pub const MAX_LEN: usize = 2048;

    /// Accepts a path that begins with a single `/` and cannot be read as
    /// another host: no `//` or `/\` at the start, no backslash or control
    /// character anywhere.
    pub fn new(path: &str) -> Option<Self> {
        let safe = path.starts_with('/')
            && !path.starts_with("//")
            && !path.starts_with("/\\")
            && path.len() <= Self::MAX_LEN
            && !path.chars().any(|c| c == '\\' || c.is_control());
        safe.then(|| Self(path.to_owned()))
    }

    /// The given path, or `/` when it is not acceptable.
    pub fn or_root(path: &str) -> Self {
        Self::new(path).unwrap_or_else(Self::root)
    }

    /// The space's front page.
    pub fn root() -> Self {
        Self("/".to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An absolute URL on the Hub host to redirect a browser to. The decider
/// builds it itself; nothing in it is taken from the request unchecked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RedirectUrl(String);

impl RedirectUrl {
    pub fn new(url: impl Into<String>) -> Self {
        Self(url.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One address of one space: where a request arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub space_id: SpaceId,
    /// The address the request came in on: the one made from the space's
    /// name, or an alias.
    pub address_id: AddressId,
}

/// Where a content session is good.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionScope {
    /// At one address of one space, and nowhere else: not at another
    /// space, and not at another address of the same space.
    Address(Place),
    /// On the content host of `host` mode, at every address on it. Access
    /// is still decided per space on every request.
    Host,
}

/// How a viewer proved who they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Credential {
    /// A content session.
    ContentSession {
        id: ContentSessionId,
        /// Where the session was issued for.
        scope: SessionScope,
    },
    /// A Hub token in the `Authorization` header.
    Token { id: TokenId },
}

/// A signed-in viewer: what the proxy needs for the identity headers and
/// the identity token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Viewer {
    pub user_id: UserId,
    /// The user name, sent as `X-OpenSeat-User`.
    pub name: String,
    /// The names of the viewer's groups, sent as `X-OpenSeat-Groups`.
    pub groups: Vec<String>,
    pub credential: Credential,
    /// When the credential ends, in milliseconds since the Unix epoch, as
    /// known when it was looked up: for a content session the earlier of
    /// its own end and its sign-in session's (which a SAML provider may
    /// set), for a token its expiry. A WebSocket opened with it is closed
    /// then. `None` when no end is known.
    pub ends_at: Option<i64>,
}

impl Viewer {
    /// The content session to name in the identity token, if the viewer
    /// came with one.
    pub fn content_session(&self) -> Option<ContentSessionId> {
        match self.credential {
            Credential::ContentSession { id, .. } => Some(id),
            Credential::Token { .. } => None,
        }
    }
}

/// Who asks to open a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visitor<'a> {
    Viewer(&'a Viewer),
    /// No valid credential came with the request.
    Anonymous,
}

/// The answer of [`AccessDecider::may_open`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccessDecision {
    Allow,
    /// Not allowed. For an anonymous browser the proxy starts the
    /// content-session flow; otherwise it answers "access denied" or `403`.
    Deny,
    /// The decision cannot be trusted: the database has been unreachable
    /// for longer than `access.max_stale`. The proxy answers `503`. A
    /// public space is never unavailable for this reason.
    Unavailable,
}

/// What [`AccessDecider::begin_content_session`] hands the proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentSessionStart {
    /// For the state cookie on the space's host.
    pub state: StateValue,
    /// Where to send the browser: the Hub host's authorize page.
    pub redirect: RedirectUrl,
}

/// What [`AccessDecider::finish_content_session`] hands the proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentSessionGrant {
    /// For the content-session cookie on the space's host.
    pub session: ContentSessionValue,
    /// Where to send the browser, taken from the verified state.
    pub return_path: ReturnPath,
}

/// What [`AccessDecider::finish_host_session`] hands the proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSessionGrant {
    /// For the content-session cookie of the content host.
    pub session: ContentSessionValue,
    /// The path of the address the flow began at, ending in `/`, such as
    /// `/s/sales/`: taken from the verified state.
    pub front: String,
    /// Where the browser was going, taken from the verified state.
    pub return_path: ReturnPath,
}

/// Decides who may open a space. Answers come from a cache over the
/// database, so that proxying survives a database outage for
/// `access.max_stale`; a revoked session, token or rule stops working
/// within `access.cache_ttl`.
pub trait AccessDecider: Send + Sync {
    /// The viewer of a content session, or `None` if the value is unknown,
    /// expired, or can no longer be vouched for.
    fn session<'a>(&'a self, value: &'a ContentSessionValue) -> PortFuture<'a, Option<Viewer>>;

    /// The viewer a Hub token belongs to, or `None` if the token is
    /// unknown, expired, or can no longer be vouched for.
    fn token<'a>(&'a self, value: &'a TokenValue) -> PortFuture<'a, Option<Viewer>>;

    /// Whether the visitor may open the space at this address. A viewer
    /// whose content session was issued for another space, or for another
    /// address of this space, is denied.
    fn may_open<'a>(&'a self, visitor: Visitor<'a>, at: Place) -> PortFuture<'a, AccessDecision>;

    /// Starts the content-session flow for a browser that arrived at an
    /// address of a space without a session. The flow returns to that
    /// address.
    fn begin_content_session<'a>(
        &'a self,
        at: Place,
        return_path: &'a ReturnPath,
    ) -> PortFuture<'a, ContentSessionStart>;

    /// Exchanges the code of the callback for a content session. `state`
    /// is the value of the state cookie; the proxy has already checked that
    /// the query carries the same value. Fails with `auth.forbidden` when
    /// the code is unknown, used, expired, or belongs to another space,
    /// another address or another state.
    fn finish_content_session<'a>(
        &'a self,
        at: Place,
        code: &'a AuthCode,
        state: &'a StateValue,
    ) -> PortFuture<'a, Result<ContentSessionGrant>>;

    /// `host` mode: exchanges the code that the Hub's own page posted to
    /// the content host for the one content session of that host. The
    /// space and the address are those the signed `state` names. The code
    /// is used up by the call, whatever its outcome. Fails with
    /// `auth.forbidden` when the code is unknown, used, expired, or was
    /// issued for another state, and in every other content mode.
    fn finish_host_session<'a>(
        &'a self,
        code: &'a AuthCode,
        state: &'a StateValue,
    ) -> PortFuture<'a, Result<HostSessionGrant>>;

    /// Whether the account still exists, is enabled and may open the
    /// space, asked for the user of an instance that runs for one user.
    /// `None` when that cannot be known at the moment; nothing is stopped
    /// on such an answer.
    fn user_may_open<'a>(&'a self, user: UserId, space_id: SpaceId)
    -> PortFuture<'a, Option<bool>>;

    /// Whether `value`, of the shape of a token of Posit Connect's form, is
    /// such a token the Hub issued: stored in any state, or revoked,
    /// expired or deleted with its user. `None` when that cannot be known
    /// at the moment. Asked only for a space that passes `Authorization`
    /// to its application. Without an answer of its own, nothing is known.
    fn connect_key_known<'a>(&'a self, value: &'a str) -> PortFuture<'a, Option<bool>> {
        let _ = value;
        Box::pin(async { None })
    }
}

/// A space's current output, as the proxy needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputDir {
    /// The top directory of the output tree.
    pub path: std::path::PathBuf,
    /// The file served for a directory path, relative to a directory.
    pub index_file: String,
    /// Changes whenever the space's current output changes. Part of
    /// every `ETag`, so that a new output is never taken for the old one.
    pub generation: String,
}

/// What a space serves instead of an application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StaticContent {
    /// The space is a service: there is nothing static about it.
    NotAJob,
    /// A job-kind space with no published output; for a variant, none
    /// rendered with its present values.
    NoOutput,
    Output(OutputDir),
    /// A job-kind space whose settings have no variant of the name asked
    /// for (stage 3d).
    NoSuchVariant,
}

/// Finds the current output of a job-kind space. Implemented by
/// `openseat-deploy`, used by `openseat-proxy`. It is asked on every
/// request to such a space and must answer from memory.
pub trait OutputLocator: Send + Sync {
    /// What the space serves for `variant`; `""` is the default rendering.
    /// For a variant that is not in a job's settings, `NoSuchVariant`; for
    /// a service, `NotAJob` whatever the variant. A variant in the
    /// settings without output rendered with its present values is
    /// `NoOutput`. On a variant's path the proxy serves `Output` and
    /// answers every other answer with `404` after the access check: such
    /// a path is never forwarded to an instance (C29).
    fn current(&self, space: SpaceId, variant: &str) -> StaticContent;
}

/// A notification as it is posted (webhooks, §4): the address, the headers
/// the Hub made (the event, the delivery id, the signature) and the exact
/// bytes of the body, which the signature covers.
#[derive(Clone)]
pub struct NotifyPost {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

// The address may hold a secret of the receiver's: `{:?}` shows none of it.
impl std::fmt::Debug for NotifyPost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyPost")
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// What a post of a notification came to, as the sender needs it (§4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyAnswer {
    /// The receiver answered: its status, and a `Retry-After` in seconds.
    Status {
        status: u16,
        retry_after: Option<u64>,
    },
    /// The rule of private addresses refused the address, before the call or
    /// at the connection.
    AddressRefused,
    /// No connection could be made, or it was cut.
    Connect,
    /// No answer within ten seconds.
    Timeout,
    /// The TLS handshake was refused.
    Tls,
}

/// Posts a notification: the one call the Hub makes to the outside for it.
/// Implemented by `openseat-hub` over the `Outbound` client of
/// `openseat-integrations`, with its own list of private hosts, no redirect
/// followed and ten seconds for the whole call; used by the sender of
/// `openseat-deploy`.
pub trait NotifyPoster: Send + Sync {
    fn post<'a>(&'a self, post: &'a NotifyPost) -> PortFuture<'a, NotifyAnswer>;
}

/// Sends one mail through the operator's server. Implemented by
/// `openseat-mail`, used by the outbox of `openseat-deploy` and by the
/// test mail of `openseat-hub`.
pub trait MailSender: Send + Sync {
    /// Sends the mail and returns the server's answer to it.
    fn send<'a>(
        &'a self,
        message: &'a crate::mail::MailMessage,
    ) -> PortFuture<'a, std::result::Result<String, crate::mail::SendError>>;
}

/// Works out who a role of a space names at this moment. Implemented by
/// `openseat-auth`, used by the outbox of `openseat-deploy`.
pub trait Recipients: Send + Sync {
    /// The people `role` names: enabled accounts that have a valid
    /// address and have not switched mail off, each once.
    fn resolve<'a>(
        &'a self,
        space: SpaceId,
        role: crate::mail::MailRole,
    ) -> PortFuture<'a, Result<Vec<crate::mail::Recipient>>>;

    /// Whether a listed address may get mail: false when an account with
    /// that address switched mail off or is disabled.
    fn wants_mail<'a>(&'a self, address: &'a crate::mail::Address) -> PortFuture<'a, Result<bool>>;

    /// The person who set up following of the space's source, as the
    /// recipient of a mail about a commit that following gave up on: an
    /// enabled account that has a valid address, has not switched mail
    /// off, and may still deploy to the space, whatever gives it that
    /// right (a role on the space, or the `admin` role). By default, a
    /// person `owner` or `collaborators` names.
    fn source_owner<'a>(
        &'a self,
        space: SpaceId,
        user: UserId,
    ) -> PortFuture<'a, Result<Option<crate::mail::Recipient>>> {
        Box::pin(async move {
            for role in [
                crate::mail::MailRole::Owner,
                crate::mail::MailRole::Collaborators,
            ] {
                let found = self.resolve(space, role).await?;
                if let Some(found) = found.into_iter().find(|r| r.user == user) {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        })
    }
}

/// The source a space follows, as polling and fetching need it (stage
/// 3a). `owner` is the person who set it up, whose connection is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowedSource {
    pub space: SpaceId,
    pub owner: UserId,
    pub integration: crate::id::IntegrationId,
    pub repository: String,
    pub git_ref: String,
    pub path: String,
}

/// Why a poll did not say where the ref points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollError {
    /// The service answered "too many requests" or "forbidden". Nothing
    /// is asked with the connection again before `wait_ms` has passed, or
    /// an hour without it.
    Refused {
        wait_ms: Option<i64>,
        message: String,
    },
    /// The service could not be reached, or answered in a way the Hub
    /// does not understand.
    Unreachable(String),
    /// The service says the repository or the ref does not exist, or the
    /// account cannot see it.
    NotFound(String),
    /// The source owner's connection cannot be used any more: its token
    /// was refused when it was refreshed.
    ConnectionMissing,
}

/// A bundle fetched for a followed deployment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedBundle {
    pub bundle: crate::id::BundleId,
    /// Whether the space had this bundle already; one that was made for
    /// this deployment alone is removed if no deployment is made of it.
    pub existing: bool,
}

/// Asks the Git service where a followed ref points and fetches a commit,
/// with the source owner's connection, through the Hub's outbound rules.
/// Implemented by `openseat-hub` over `openseat-integrations`, used by the
/// follower of `openseat-deploy`.
pub trait SourcePoller: Send + Sync {
    /// The commit the ref points at.
    fn head<'a>(
        &'a self,
        source: &'a FollowedSource,
    ) -> PortFuture<'a, std::result::Result<String, PollError>>;

    /// Fetches `commit` of the source's repository and stores it as a
    /// bundle of the space. Errors carry the codes of a deployment from a
    /// source: `source.not_found`, `too_large`, `rejected` (the commit
    /// cannot be deployed) and `unavailable` (it may work later).
    fn fetch<'a>(
        &'a self,
        source: &'a FollowedSource,
        commit: &'a str,
    ) -> PortFuture<'a, Result<FetchedBundle>>;
}

/// Says whether the person who set up following may still deploy with
/// it (C13): an enabled account with the `collaborator` or `owner` role
/// on the space, a connection in state `ok` to the integration, and a
/// sign-in in person within `sources.follow_max_idle`. Implemented by
/// `openseat-auth`, used by the follower of `openseat-deploy` before every
/// poll.
pub trait FollowGuard: Send + Sync {
    /// `None` when they may; otherwise why following must stop.
    fn owner_can_deploy<'a>(
        &'a self,
        source: &'a FollowedSource,
        now: i64,
    ) -> PortFuture<'a, Result<Option<crate::api::sources::FollowStop>>>;
}

// ---------------------------------------------------------------------------
// Placement: implemented by `openseat-hub` over the store, used by
// `openseat-dispatch` (stage 5, piece 5.2c1).

use crate::id::{NodeId, VersionId};

/// A space's limits on instances, as the settings of the claiming node's
/// spec have them. They hold for the cluster as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceLimits {
    /// `max_instances`.
    pub max: u32,
    /// `min_instances`.
    pub min: u32,
    /// `capacity.nodes = "one"`: the first claim of the space makes the
    /// claimant its holder, and a claim of another member is refused with
    /// [`Claimed::HeldBy`] (C75). A claim of a space that is not so kept,
    /// at the space's present number, frees it.
    pub one: bool,
}

/// Why a node asks for a place (C126).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimReason {
    /// Requests wait, or spare slots are wanted. Refused when the
    /// instances of the present `wanted` number have reached the maximum.
    Demand,
    /// The space is below its minimum. Refused as `Demand` is, and also
    /// once the minimum is met: of two nodes that both saw one missing,
    /// one adds. Also refused while the space has been below its minimum
    /// for less than 30 seconds and the node holds more of its instances
    /// than an active member that can start instances and is not draining
    /// (C166).
    Minimum,
    /// The first instance of a change, started before the change is
    /// written. Refused only when all instances of the space have reached
    /// twice the maximum.
    Candidate,
}

/// The answer to a claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claimed {
    /// The place is the node's: it may start the instance.
    Yes,
    /// No room. The node starts nothing, as on a host without room.
    Full,
    /// The node built its spec from a `wanted` number that is not the
    /// space's present one, which is given. It builds the spec again
    /// before it asks again.
    Stale { wanted: i64 },
    /// Another node holds the space alone (C75), and is named. The node
    /// starts nothing of the space and does not ask again soon.
    HeldBy(NodeId),
    /// The user's own instance of the space is on another node.
    UserElsewhere(NodeId),
}

/// What a place stamped anew came to (C131(5)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restamped {
    /// The new number is not the space's present one: nothing was moved.
    Stale,
    /// What fits under the maximum was moved. `left` places did not fit
    /// and stay at the old number; `0` when all were moved.
    Moved { left: u32 },
}

/// The instances a node runs of one version of a space, started for one
/// `wanted` number: what a comparison is given. With `user`, they are
/// that user's own instances: the comparison also puts the count of the
/// user's row right (C131(6)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningPlaces {
    pub space: SpaceId,
    pub version: VersionId,
    pub wanted: i64,
    pub user: Option<UserId>,
    pub count: u32,
    /// Instances of that user that run without a place: they are in no
    /// entry, and count only towards the user's row, which is not
    /// freed under them (C155(2)).
    pub unplaced: u32,
}

/// What a comparison found running without a place: `lacking` instances
/// of the version, started for the number. The node claims a place for
/// each, or stops it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dropped {
    pub space: SpaceId,
    pub version: VersionId,
    pub wanted: i64,
    pub lacking: u32,
}

/// Where the instances of a space may run among the members of a cluster
/// (stage 5, §5). Every call is about the instances of the node that
/// asks. An error is the database's: the caller treats it as a refusal.
///
/// A Hub that is alone on its database sets none, and its dispatcher
/// decides alone.
pub trait Placement: Send + Sync {
    /// Asks for a place for one more instance of `version`, whose spec was
    /// built from the number `wanted`. With `user`, the instance is that
    /// user's own.
    fn claim<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<Claimed>>;

    /// As [`Placement::claim`], for a start that the poll for spaces
    /// below their minimum asked for: `short_for_ms` is how long this
    /// node has been told that the space is below its minimum without a
    /// break (C166). A `Placement` that does not spread the minimum
    /// ignores it, and so does the default.
    #[allow(clippy::too_many_arguments)]
    fn claim_after<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
        short_for_ms: u64,
    ) -> PortFuture<'a, Result<Claimed>> {
        let _ = short_for_ms;
        self.claim(space, version, wanted, limits, reason, user)
    }

    /// Gives a place back: the instance has stopped, or did not start.
    fn give_back<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<()>>;

    /// Gives a place back before an idle instance is stopped to scale
    /// down. `false`, and the place is kept, when the space would then
    /// have fewer instances than `min`: the instance must stay. With
    /// `user` the instance is that user's own, and the count of the
    /// user's row goes down with the place.
    fn shrink<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        min: u32,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<bool>>;

    /// The name of the member `node`, as the balancer's cookie names it
    /// (C98, C110): `None` for a member that is not known. A Hub with no
    /// cluster knows none.
    fn name_of<'a>(&'a self, node: NodeId) -> PortFuture<'a, Result<Option<String>>> {
        let _ = node;
        Box::pin(async { Ok(None) })
    }

    /// Moves the node's places of `version` from one number to another:
    /// the node's spec did not change with the number, so nothing
    /// restarts (C99). [`Restamped::Stale`] when `to` is not the space's
    /// present number. The places that would take the cluster over the
    /// maximum `max` are not moved (C131(5)).
    fn restamp<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        from: i64,
        to: i64,
        max: u32,
    ) -> PortFuture<'a, Result<Restamped>>;

    /// Says that the node was given a spec of the space built from the
    /// number `wanted`, with the minimum `min`: a space with a minimum
    /// and no instance yet is so known to be below it (C126).
    fn declare<'a>(&'a self, space: SpaceId, wanted: i64, min: u32) -> PortFuture<'a, Result<()>>;

    /// Compares the node's places with `running`, which is all it runs:
    /// places for instances that are not there are given back. What runs
    /// without a place is answered. Nothing is added. The spaces of
    /// `unseen` are left as they are.
    fn compare<'a>(
        &'a self,
        running: &'a [RunningPlaces],
        unseen: &'a Unseen,
    ) -> PortFuture<'a, Result<Vec<Dropped>>>;
}

/// Where a node may run instances that it does not know of: what it counts
/// there is not all it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unseen {
    pub spaces: Vec<SpaceId>,
    /// The backends that have not listed their instances: every space that is
    /// on one of them, has a version there, or is on none yet.
    pub backends: Vec<String>,
}

#[cfg(test)]
mod access_tests {
    use super::*;
    use crate::error::{Error, ErrorCode};
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    /// Runs a future that never waits.
    fn now<T>(mut future: PortFuture<'_, T>) -> T {
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("the test decider never waits"),
        }
    }

    /// A decider with one user, one private space and one public space.
    struct Fixed {
        private: SpaceId,
        address: AddressId,
        public: SpaceId,
        user: UserId,
        session: ContentSessionId,
        stale: bool,
    }

    impl Fixed {
        fn viewer(&self, credential: Credential) -> Viewer {
            Viewer {
                user_id: self.user,
                name: "alice".into(),
                groups: vec!["data-science".into()],
                credential,
                ends_at: None,
            }
        }
    }

    impl AccessDecider for Fixed {
        fn session<'a>(&'a self, value: &'a ContentSessionValue) -> PortFuture<'a, Option<Viewer>> {
            Box::pin(async move {
                (value.expose() == "good-session").then(|| {
                    self.viewer(Credential::ContentSession {
                        id: self.session,
                        scope: SessionScope::Address(Place {
                            space_id: self.private,
                            address_id: self.address,
                        }),
                    })
                })
            })
        }

        fn token<'a>(&'a self, value: &'a TokenValue) -> PortFuture<'a, Option<Viewer>> {
            Box::pin(async move {
                (value.expose() == "ost_good")
                    .then(|| self.viewer(Credential::Token { id: TokenId::new() }))
            })
        }

        fn may_open<'a>(
            &'a self,
            visitor: Visitor<'a>,
            at: Place,
        ) -> PortFuture<'a, AccessDecision> {
            Box::pin(async move {
                if at.space_id == self.public {
                    return AccessDecision::Allow;
                }
                if self.stale {
                    return AccessDecision::Unavailable;
                }
                match visitor {
                    Visitor::Anonymous => AccessDecision::Deny,
                    Visitor::Viewer(viewer) => match viewer.credential {
                        Credential::ContentSession {
                            scope: SessionScope::Address(issued_for),
                            ..
                        } if issued_for != at => AccessDecision::Deny,
                        _ => AccessDecision::Allow,
                    },
                }
            })
        }

        fn begin_content_session<'a>(
            &'a self,
            at: Place,
            return_path: &'a ReturnPath,
        ) -> PortFuture<'a, ContentSessionStart> {
            Box::pin(async move {
                let state = StateValue::new(format!("signed:{}", return_path.as_str()));
                ContentSessionStart {
                    redirect: RedirectUrl::new(format!(
                        "https://hub.example.com/auth/authorize?space={}&state=X",
                        at.space_id
                    )),
                    state,
                }
            })
        }

        fn finish_content_session<'a>(
            &'a self,
            at: Place,
            code: &'a AuthCode,
            state: &'a StateValue,
        ) -> PortFuture<'a, Result<ContentSessionGrant>> {
            Box::pin(async move {
                let path = state.expose().strip_prefix("signed:");
                let here = Place {
                    space_id: self.private,
                    address_id: self.address,
                };
                match path {
                    Some(path) if code.expose() == "good-code" && at == here => {
                        Ok(ContentSessionGrant {
                            session: ContentSessionValue::new("good-session"),
                            return_path: ReturnPath::or_root(path),
                        })
                    }
                    _ => Err(Error::new(
                        ErrorCode::AuthForbidden,
                        "The sign-in for this space has expired. Open the space again.",
                    )),
                }
            })
        }

        fn finish_host_session<'a>(
            &'a self,
            _code: &'a AuthCode,
            _state: &'a StateValue,
        ) -> PortFuture<'a, Result<HostSessionGrant>> {
            Box::pin(async move {
                Err(Error::new(
                    ErrorCode::AuthForbidden,
                    "This server has no content host.",
                ))
            })
        }

        fn user_may_open<'a>(
            &'a self,
            user: UserId,
            space_id: SpaceId,
        ) -> PortFuture<'a, Option<bool>> {
            Box::pin(async move {
                (!self.stale).then_some(user == self.user || space_id == self.public)
            })
        }
    }

    fn decider(stale: bool) -> (Arc<dyn AccessDecider>, Place, Place) {
        let fixed = Fixed {
            private: SpaceId::new(),
            address: AddressId::new(),
            public: SpaceId::new(),
            user: UserId::new(),
            session: ContentSessionId::new(),
            stale,
        };
        let private = Place {
            space_id: fixed.private,
            address_id: fixed.address,
        };
        let public = Place {
            space_id: fixed.public,
            address_id: AddressId::new(),
        };
        (Arc::new(fixed), private, public)
    }

    fn elsewhere() -> Place {
        Place {
            space_id: SpaceId::new(),
            address_id: AddressId::new(),
        }
    }

    #[test]
    fn the_port_is_usable_behind_an_arc_from_another_thread() {
        let (decider, private, _) = decider(false);
        let other = Arc::clone(&decider);
        let decision = std::thread::spawn(move || {
            let value = ContentSessionValue::new("good-session");
            let viewer = now(other.session(&value)).expect("a known session");
            now(other.may_open(Visitor::Viewer(&viewer), private))
        })
        .join()
        .unwrap();
        assert_eq!(decision, AccessDecision::Allow);

        // The futures can be handed to a multi-threaded runtime.
        fn assert_send<T: Send>(_: &T) {}
        let value = TokenValue::new("ost_good");
        let future = decider.token(&value);
        assert_send(&future);
        assert!(now(future).is_some());
    }

    #[test]
    fn unknown_credentials_give_no_viewer_and_anonymous_is_denied() {
        let (decider, private, public) = decider(false);
        assert_eq!(
            now(decider.session(&ContentSessionValue::new("forged"))),
            None
        );
        assert_eq!(now(decider.token(&TokenValue::new(""))), None);
        assert_eq!(
            now(decider.may_open(Visitor::Anonymous, private)),
            AccessDecision::Deny
        );
        assert_eq!(
            now(decider.may_open(Visitor::Anonymous, public)),
            AccessDecision::Allow
        );
    }

    #[test]
    fn a_content_session_of_one_address_does_not_open_another() {
        let (decider, private, _) = decider(false);
        let value = ContentSessionValue::new("good-session");
        let viewer = now(decider.session(&value)).unwrap();
        assert!(viewer.content_session().is_some());
        assert_eq!(
            now(decider.may_open(Visitor::Viewer(&viewer), private)),
            AccessDecision::Allow
        );
        assert_eq!(
            now(decider.may_open(Visitor::Viewer(&viewer), elsewhere())),
            AccessDecision::Deny
        );
        // Nor at another address of the same space.
        let alias = Place {
            address_id: AddressId::new(),
            ..private
        };
        assert_eq!(
            now(decider.may_open(Visitor::Viewer(&viewer), alias)),
            AccessDecision::Deny
        );
        // A token is not bound to a space, and names no content session.
        let token = now(decider.token(&TokenValue::new("ost_good"))).unwrap();
        assert_eq!(token.content_session(), None);
    }

    #[test]
    fn a_stale_cache_is_unavailable_except_for_public_spaces() {
        let (decider, private, public) = decider(true);
        let value = ContentSessionValue::new("good-session");
        let viewer = now(decider.session(&value)).unwrap();
        assert_eq!(
            now(decider.may_open(Visitor::Viewer(&viewer), private)),
            AccessDecision::Unavailable
        );
        assert_eq!(
            now(decider.may_open(Visitor::Anonymous, public)),
            AccessDecision::Allow
        );
    }

    #[test]
    fn the_content_session_flow_returns_to_the_path_it_started_from() {
        let (decider, private, _) = decider(false);
        let path = ReturnPath::new("/page?tab=2").unwrap();
        let start = now(decider.begin_content_session(private, &path));
        assert!(
            start
                .redirect
                .as_str()
                .starts_with("https://hub.example.com/auth/authorize?")
        );

        let grant =
            now(decider.finish_content_session(private, &AuthCode::new("good-code"), &start.state))
                .unwrap();
        assert_eq!(grant.return_path.as_str(), "/page?tab=2");
        assert_eq!(grant.session.expose(), "good-session");

        // A wrong code, a foreign state, and another space are all refused.
        for (space, code, state) in [
            (private, "bad-code", start.state.clone()),
            (private, "good-code", StateValue::new("forged")),
            (elsewhere(), "good-code", start.state.clone()),
        ] {
            let err = now(decider.finish_content_session(space, &AuthCode::new(code), &state))
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::AuthForbidden);
        }
    }

    #[test]
    fn a_return_path_cannot_name_another_host() {
        for good in ["/", "/page", "/a/b?x=1&y=2#frag", "/a%2F..%2Fb", "/ünï"] {
            assert_eq!(ReturnPath::new(good).unwrap().as_str(), good);
        }
        for bad in [
            "",
            "page",
            "//evil.example.com/",
            "/\\evil.example.com",
            "/a\\b",
            "https://evil.example.com/",
            "/a\r\nSet-Cookie: x=1",
            "/a\tb",
            "/a\0b",
            " /page",
        ] {
            assert_eq!(ReturnPath::new(bad), None, "{bad:?}");
            assert_eq!(ReturnPath::or_root(bad).as_str(), "/");
        }
        assert_eq!(ReturnPath::new(&format!("/{}", "a".repeat(2048))), None);
        assert!(ReturnPath::new(&format!("/{}", "a".repeat(2047))).is_some());
    }

    #[test]
    fn credentials_do_not_appear_in_debug_output() {
        let shown = format!(
            "{:?} {:?} {:?} {:?}",
            ContentSessionValue::new("s3cr3t-a"),
            TokenValue::new("s3cr3t-b"),
            StateValue::new("s3cr3t-c"),
            AuthCode::new("s3cr3t-d"),
        );
        assert!(!shown.contains("s3cr3t"), "{shown}");
        assert!(shown.contains("TokenValue(..)"));
        let grant = ContentSessionGrant {
            session: ContentSessionValue::new("s3cr3t-e"),
            return_path: ReturnPath::root(),
        };
        assert!(!format!("{grant:?}").contains("s3cr3t"));
    }
}
