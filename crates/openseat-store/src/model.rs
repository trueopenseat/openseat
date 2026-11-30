//! Row types, shared by every implementation.

use openseat_types::id::{SpaceId, SpaceName, UserId, VersionId};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;

/// Milliseconds since the Unix epoch, UTC. The Hub writes every timestamp;
/// the database never does.
pub type Millis = i64;

/// Defines an enum stored as text.
macro_rules! text_enum {
    ($(#[$doc:meta])* $name:ident { $( $variant:ident => $text:literal ),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $( $variant, )* }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $( $name::$variant => $text, )* }
            }

            pub fn parse(text: &str) -> Option<Self> {
                match text { $( $text => Some($name::$variant), )* _ => None }
            }
        }
    };
}

text_enum! {
    /// What an account may do on the server.
    ServerRole { Admin => "admin", Publisher => "publisher", Viewer => "viewer" }
}

text_enum! {
    /// What a space runs.
    SpaceKind { Service => "service" }
}

/// An account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub id: UserId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub name: String,
    pub email: Option<String>,
    pub role: ServerRole,
    pub password_hash: String,
    pub must_change_password: bool,
    pub otp_expires_at: Option<Millis>,
    pub disabled: bool,
}

/// A space.
#[derive(Clone, Debug, PartialEq)]
pub struct Space {
    pub id: SpaceId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub name: SpaceName,
    pub content_type: String,
    pub kind: SpaceKind,
    pub title: Option<String>,
    pub owner_id: UserId,
    pub visibility: Visibility,
    /// The settings the space itself sets, before defaults.
    pub settings: SpaceSettings,
    pub active_version_id: Option<VersionId>,
    /// Raised by every change to the space's secrets.
    pub secrets_revision: i64,
    /// The node the space's instances run on.
    pub node_id: String,
}

/// The right to do one named thing, held by one holder until it expires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub name: String,
    pub holder: String,
    /// Raised each time the lease passes to a holder. Work done under a
    /// lease carries this number, so that a late write of a former holder
    /// can be recognised.
    pub fencing: i64,
    pub expires_at: Millis,
}
