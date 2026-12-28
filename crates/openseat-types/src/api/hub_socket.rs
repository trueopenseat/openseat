//! The Hub socket, attaching integrations to spaces, consent and approval
//! (stage 2b, milestone 2b.3).
//!
//! Each unit of a space (an instance or a run) has a Unix socket of its
//! own on which the Hub answers HTTP/1.1 with JSON bodies. Its path is in
//! the unit's environment as `OPENSEAT_HUB_SOCKET`. The socket identifies
//! the space: the Hub accepts a connection only from the space's own user.

use super::{Method, Route, Timestamp, path};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The variable that holds the path of the unit's Hub socket.
pub const HUB_SOCKET_ENV: &str = "OPENSEAT_HUB_SOCKET";

/// The largest body the Hub reads on a Hub socket, in bytes.
pub const MAX_BODY: usize = 16 * 1024;

/// Requests a second per unit's socket, and the burst allowed.
pub const RATE_PER_SECOND: u32 = 10;
pub const RATE_BURST: u32 = 20;
/// The limit per space is this many times the limit per socket (S2B-25).
pub const SPACE_RATE_FACTOR: u32 = 5;
/// Connections open at once on one unit's socket; the space's sockets
/// together take [`SPACE_RATE_FACTOR`] times as many. A connection beyond
/// is closed at once.
pub const MAX_CONNECTIONS: usize = 8;
/// Connections open at once on all the sockets of one space.
pub const MAX_SPACE_CONNECTIONS: usize = MAX_CONNECTIONS * SPACE_RATE_FACTOR as usize;
/// `limits.hub_socket_connections` is at least this many times
/// [`MAX_SPACE_CONNECTIONS`], so that a few spaces at their own limit
/// cannot take every connection of the Hub's sockets.
pub const TOTAL_CONNECTIONS_FACTOR: usize = 4;
/// The time a client has, from its connection, to send a whole request,
/// its headers and its body. A connection serves one request.
pub const REQUEST_SECONDS: u64 = 10;
/// The longest a connection stays open, its answer included.
pub const CONNECTION_SECONDS: u64 = 60;

/// `GET /spaces/{name}/integrations`. `collaborator`, scope `read`.
/// Answers `200` with a list of [`Attachment`].
pub const LIST_ATTACHMENTS: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/integrations");

/// `PUT /spaces/{name}/integrations/{integration}`. The space's owner, or
/// an administrator for `service`; scope `deploy`; a recent sign-in. On a
/// space that a galaxy owns, `viewer` needs `space.deploy` there, and `owner`
/// is `409` `space.galaxy_owned`. Body [`Attach`]; answers `200` with
/// [`Attachment`].
pub const ATTACH: Route = Route::new(
    Method::Put,
    "/api/v1/spaces/{name}/integrations/{integration}",
);

/// `DELETE /spaces/{name}/integrations/{integration}`. The space's owner
/// (an administrator for `service`); scope `deploy`; a recent sign-in. On a
/// space that a galaxy owns, `space.deploy` there for `viewer`, and an
/// administrator for `service`. Answers `204`. The grants viewers gave for it
/// lapse.
pub const DETACH: Route = Route::new(
    Method::Delete,
    "/api/v1/spaces/{name}/integrations/{integration}",
);

/// `POST /spaces/{name}/owner-approval` with [`Approve`]. The space's
/// owner, scope `deploy`, a recent sign-in. Answers `200` with
/// [`OwnerApproval`], and `409` `space.galaxy_owned` on a galaxy's space.
pub const APPROVE: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/owner-approval");

/// `GET /users/me/grants`. Any user, scope `read`. Answers `200` with a
/// list of [`Grant`].
pub const MY_GRANTS: Route = Route::new(Method::Get, "/api/v1/users/me/grants");

/// `DELETE /users/me/grants/{id}`. Any user, scope `deploy`. Answers
/// `204`. Tokens already handed out stay valid at the service (B15).
pub const WITHDRAW_GRANT: Route = Route::new(Method::Delete, "/api/v1/users/me/grants/{id}");

pub fn attachments_path(space: &str) -> String {
    path(&LIST_ATTACHMENTS, &[space])
}

pub fn attach_path(space: &str, integration: &str) -> String {
    path(&ATTACH, &[space, integration])
}

pub fn approve_path(space: &str) -> String {
    path(&APPROVE, &[space])
}

pub fn withdraw_grant_path(id: &str) -> String {
    path(&WITHDRAW_GRANT, &[id])
}

/// The path of the page an application sends a viewer to.
pub const CONNECT_PAGE_PATH: &str = "/auth/connect";

/// The sentence shown wherever a grant can be withdrawn (B15).
pub const HANDED_OUT_SENTENCE: &str = "Withdrawing stops the Hub from handing out your token to \
     this space. A token already handed out stays valid at the service until it expires; to end \
     it sooner, revoke the application's access in your account settings at the service.";

/// How an integration is attached to a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachedAs {
    /// The application obtains the token of the viewer it serves, after
    /// the viewer agreed.
    Viewer,
    /// The space obtains the integration's own token.
    Service,
    /// A job obtains its owner's token, for a state the owner approved.
    Owner,
}

impl AttachedAs {
    pub const fn as_str(self) -> &'static str {
        match self {
            AttachedAs::Viewer => "viewer",
            AttachedAs::Service => "service",
            AttachedAs::Owner => "owner",
        }
    }

    pub fn parse(text: &str) -> Option<AttachedAs> {
        match text {
            "viewer" => Some(AttachedAs::Viewer),
            "service" => Some(AttachedAs::Service),
            "owner" => Some(AttachedAs::Owner),
            _ => None,
        }
    }
}

impl fmt::Display for AttachedAs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The body of [`ATTACH`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attach {
    #[serde(rename = "as")]
    pub attached_as: AttachedAs,
    /// For `owner`, required: the state the owner saw, the
    /// `current_state` of [`OwnerApproval`], as [`Approve`] carries it.
    /// The Hub refuses with `409` `conflict.revision` when the state is no
    /// longer that one. Attaching approves that state only while nothing
    /// was ever approved for the space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// An integration attached to a space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub integration: String,
    #[serde(rename = "as")]
    pub attached_as: AttachedAs,
    /// The user who attached it; empty if that account was removed.
    pub attached_by: String,
    pub attached_at: Timestamp,
}

/// A viewer's consent for one space and one integration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub space: String,
    pub owner: String,
    pub integration: String,
    /// The name of the external account the grant was given for, as the
    /// service showed it when the viewer connected.
    pub account: String,
    /// The service's id of that account, by which the grant is matched.
    #[serde(default)]
    pub account_id: String,
    pub scopes: Vec<String>,
    pub granted_at: Timestamp,
    #[serde(default)]
    pub last_used_at: Option<Timestamp>,
}

/// Whether the space's current state is the one its owner put in place or
/// approved (B13).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerApproval {
    pub approved: bool,
    /// A digest of the approved state: the active version, the settings,
    /// the secrets and, from stage 4, the backend. Absent if nothing was
    /// approved yet.
    #[serde(default)]
    pub approved_state: Option<String>,
    /// A digest of the current state, in the same form.
    pub current_state: String,
    /// The parts of the current state that differ from the approved one,
    /// with who changed each last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<StateChange>,
    /// The backend the space runs on, which approving approves (stage 4);
    /// absent while the space has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Whether the space's backend is unprotected (stage 4). Shown only:
    /// an unprotected backend gets no external token, approved or not.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub backend_unprotected: bool,
}

/// A part of a space's state that differs from what its owner approved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateChange {
    /// `version`, `settings`, `secrets` or, from stage 4, `backend`.
    pub part: String,
    /// Who changed it last, if the event log still says.
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub at: Option<super::Timestamp>,
    /// For `version`: the number of the version now active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    /// For `settings` and `secrets`: the names of the settings and secrets
    /// changed since the approval, as far as the event log still says;
    /// never their values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    /// For `backend`: the backend the owner approved, absent if none was;
    /// the space's backend now is the approval's `backend`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_backend: Option<String>,
}

/// The body of `POST /spaces/{name}/owner-approval`: the state the owner
/// saw and approves, the `current_state` of [`OwnerApproval`]. The Hub
/// refuses with `409` `conflict.revision` when the state is no longer
/// that one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approve {
    pub state: String,
}

/// The body of `POST /v1/integrations/{name}/token` on a Hub socket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRequest {
    /// The identity token of the request the application is handling
    /// (the header `X-OpenSeat-Identity`). Needed for `viewer`.
    #[serde(default)]
    pub identity: Option<String>,
    /// The path on the space's address the viewer is sent back to after
    /// connecting or agreeing. `/` when absent.
    #[serde(default, rename = "return")]
    pub return_path: Option<String>,
}

/// The answer to a token request that succeeded.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenAnswer {
    pub access_token: String,
    pub token_type: String,
    /// `null` if the service's tokens do not end.
    pub expires_at: Option<Timestamp>,
    pub scopes: Vec<String>,
    /// The external account the token acts as; for a service integration,
    /// its name.
    pub account: String,
}

impl fmt::Debug for TokenAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenAnswer")
            .field("access_token", &"..")
            .field("token_type", &self.token_type)
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .field("account", &self.account)
            .finish()
    }
}

/// Whether a `return` path may be used: it begins with one `/` that is
/// not followed by `/` or `\`, and holds no control character. Returns why
/// not.
pub fn return_path_problem(value: &str) -> Option<&'static str> {
    let bytes = value.as_bytes();
    if bytes.first() != Some(&b'/') {
        return Some("it does not begin with `/`");
    }
    if matches!(bytes.get(1), Some(b'/' | b'\\')) {
        return Some("it begins with `//` or `/\\`, which a browser reads as another host");
    }
    if value.chars().any(char::is_control) {
        return Some("it holds a control character");
    }
    if value.len() > 2048 {
        return Some("it is longer than 2048 bytes");
    }
    // A `..` segment, also percent-encoded, would leave the path the
    // space's address names, for instance its prefix in `host` mode.
    let path = value.split(['?', '#']).next().unwrap_or_default();
    let climbs = path.split(['/', '\\']).any(|segment| {
        matches!(
            segment.to_ascii_lowercase().as_str(),
            ".." | "%2e%2e" | ".%2e" | "%2e."
        )
    });
    if climbs {
        return Some("it holds a `..` segment");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_without_a_backend_serialises_as_before() {
        let mut approval = OwnerApproval {
            approved: true,
            approved_state: Some("sha256:a".into()),
            current_state: "sha256:a".into(),
            changed: Vec::new(),
            backend: None,
            backend_unprotected: false,
        };
        let before = serde_json::json!({
            "approved": true, "approved_state": "sha256:a", "current_state": "sha256:a"
        });
        assert_eq!(serde_json::to_value(&approval).unwrap(), before);
        assert_eq!(
            serde_json::from_value::<OwnerApproval>(before).unwrap(),
            approval
        );
        approval.backend = Some("default".into());
        approval.backend_unprotected = true;
        let value = serde_json::to_value(&approval).unwrap();
        assert_eq!(value["backend"], "default");
        assert_eq!(value["backend_unprotected"], true);
        assert_eq!(
            serde_json::from_value::<OwnerApproval>(value.clone()).unwrap(),
            approval
        );
        // An older client, which knows none of the new fields, reads it.
        #[derive(Deserialize)]
        struct Older {
            approved: bool,
            current_state: String,
        }
        let older: Older = serde_json::from_value(value).unwrap();
        assert!(older.approved);
        assert_eq!(older.current_state, "sha256:a");
    }

    #[test]
    fn a_changed_backend_serialises_as_before_without_it() {
        let before =
            serde_json::json!({ "part": "version", "by": "bob", "at": null, "version": 2 });
        let change: StateChange = serde_json::from_value(before.clone()).unwrap();
        assert_eq!(change.approved_backend, None);
        assert_eq!(serde_json::to_value(&change).unwrap(), before);
        let moved = StateChange {
            part: "backend".into(),
            by: None,
            at: None,
            version: None,
            names: Vec::new(),
            approved_backend: Some("a".into()),
        };
        let value = serde_json::to_value(&moved).unwrap();
        assert_eq!(
            value,
            serde_json::json!({ "part": "backend", "by": null, "at": null, "approved_backend": "a" })
        );
        assert_eq!(serde_json::from_value::<StateChange>(value).unwrap(), moved);
    }

    #[test]
    fn a_return_path_is_one_absolute_path_on_the_same_host() {
        for good in [
            "/",
            "/report?x=1",
            "/a/b#c",
            "/%2F%2Fevil",
            "/a..b/c",
            "/x?y=/../z",
        ] {
            assert_eq!(return_path_problem(good), None, "{good}");
        }
        for climbing in [
            "/..",
            "/a/../b",
            "/a/%2e%2E/b",
            "/a/.%2e",
            "/a\\..\\b",
            "/../?x",
        ] {
            assert!(return_path_problem(climbing).is_some(), "{climbing}");
        }
        for bad in [
            "",
            "relative",
            "//evil.example",
            "/\\evil",
            "/a\nb",
            "/a\rb",
            "/a\tb",
            "/\u{7f}",
            "/\u{85}x",
            "https://evil.example/",
        ] {
            assert!(return_path_problem(bad).is_some(), "{bad:?}");
        }
        assert!(return_path_problem(&format!("/{}", "a".repeat(3000))).is_some());
    }

    #[test]
    fn attaching_names_one_of_three_ways() {
        let body: Attach = serde_json::from_str(r#"{"as":"owner"}"#).unwrap();
        assert_eq!(body.attached_as, AttachedAs::Owner);
        assert!(serde_json::from_str::<Attach>(r#"{"as":"admin"}"#).is_err());
        assert!(serde_json::from_str::<Attach>(r#"{"as":"viewer","x":1}"#).is_err());
        for way in [AttachedAs::Viewer, AttachedAs::Service, AttachedAs::Owner] {
            assert_eq!(AttachedAs::parse(way.as_str()), Some(way));
        }
    }

    #[test]
    fn a_token_answer_never_shows_its_token_in_debug_output() {
        let answer = TokenAnswer {
            access_token: "secret-token".to_owned(),
            token_type: "bearer".to_owned(),
            expires_at: None,
            scopes: vec![],
            account: "a".to_owned(),
        };
        assert!(!format!("{answer:?}").contains("secret-token"));
    }

    #[test]
    fn the_routes_fill_their_paths() {
        assert_eq!(
            attach_path("team", "github"),
            "/api/v1/spaces/team/integrations/github"
        );
        assert_eq!(approve_path("team"), "/api/v1/spaces/team/owner-approval");
        assert_eq!(attachments_path("team"), "/api/v1/spaces/team/integrations");
        assert_eq!(withdraw_grant_path("g1"), "/api/v1/users/me/grants/g1");
    }
}
