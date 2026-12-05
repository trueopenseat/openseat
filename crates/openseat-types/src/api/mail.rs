//! Mail (stage 3a): whom a space's runs are mailed to, a user's own
//! switch, and the administrator's test mail.

use super::{Method, Route, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/mail`. `collaborator`, scope `read`. Query
/// [`MailQuery`]. Answers `200` with [`MailSettings`], with empty lists
/// when none are set.
pub const GET: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/mail");

/// `PUT /spaces/{name}/mail`. `owner`, scope `deploy`. Takes `If-Match`
/// with the `revision` read, `0` when none are set. Body
/// [`SetMailSettings`]; answers `200` with [`MailSettings`]. Refused with
/// `400` `mail.invalid` or `mail.recipient_not_allowed`, `409`
/// `mail.not_configured`, `mail.not_job` or `conflict.revision`. Two
/// empty lists remove the settings. Query [`MailQuery`]: a variant's
/// settings take the revision of that variant's own.
pub const PUT: Route = Route::new(Method::Put, "/api/v1/spaces/{name}/mail").with_if_match();

/// `PUT /users/me/mail`. Any role, scope `deploy`. Body [`SetMailOff`];
/// answers `200` with the caller's `User`.
pub const ME: Route = Route::new(Method::Put, "/api/v1/users/me/mail");

/// `POST /admin/mail/test`. `admin`. Body [`TestMail`]; answers `200` with
/// [`TestMailResult`], or `409` `mail.not_configured`.
pub const TEST: Route = Route::new(Method::Post, "/api/v1/admin/mail/test");

pub fn mail_path(space: &SpaceName) -> String {
    path(&GET, &[space.as_str()])
}

/// The query of [`GET`] and [`PUT`] (stage 3d): the variant whose own
/// settings are meant; absent, the space's. A name the settings do not
/// have is `404` `variants.unknown`; an empty one, and any other field,
/// `400` `request.invalid`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl MailQuery {
    /// `?variant=<name>`, or nothing for the space's own.
    pub fn to_query(&self) -> String {
        super::QueryBuilder::new()
            .opt("variant", self.variant.as_ref())
            .finish()
    }
}

/// The `If-Match` value of a variant's own mail settings (stage 3d): the
/// variant's name and the revision read, `apac:1`. Each variant's
/// revisions count on their own, so a bare revision could be taken for
/// another variant's. The space's own settings keep the bare revision.
pub fn variant_if_match(variant: &str, revision: i64) -> String {
    format!("{variant}:{revision}")
}

/// Reads a value of [`variant_if_match`], quoted or not: the variant's
/// name and the revision. `None` for anything else.
pub fn parse_variant_if_match(value: &str) -> Option<(&str, i64)> {
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    let (variant, revision) = value.rsplit_once(':')?;
    if variant.is_empty() || revision.is_empty() || !revision.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((variant, revision.parse().ok()?))
}

/// A space's mail settings, or a variant's own (stage 3d).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSettings {
    /// Whom a run that succeeded is mailed to: `owner`, `collaborators`,
    /// `viewers` or addresses.
    pub on_success: Vec<String>,
    /// Whom a run that failed, timed out or was lost is mailed to.
    pub on_failure: Vec<String>,
    /// The name of the user who set them last; null when none are set, or
    /// when that account was deleted.
    pub set_by: Option<String>,
    /// Raised by each change; `0` when none are set. A change sends it in
    /// `If-Match`; for a variant's, as [`variant_if_match`] writes it.
    pub revision: i64,
    /// The variant these are of; absent for the space's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// For a variant: whether it has settings of its own. Without them
    /// its failures are mailed to the space's `on_failure` list and its
    /// successes to nobody; with them, only its own lists count, so an
    /// empty `on_failure` mails its failures to nobody. Absent for the
    /// space's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<bool>,
}

/// The body of `PUT .../mail`. A list that is absent is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetMailSettings {
    #[serde(default)]
    pub on_success: Vec<String>,
    #[serde(default)]
    pub on_failure: Vec<String>,
}

/// The body of `PUT /users/me/mail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetMailOff {
    /// True: the Hub sends this user no mail at all.
    pub off: bool,
}

/// The body of `POST /admin/mail/test`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestMail {
    /// One plain address.
    pub to: String,
}

/// What became of a test mail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestMailResult {
    /// Whether the server accepted the mail.
    pub accepted: bool,
    /// The server's answer when it accepted the mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// What went wrong when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn mail_shapes_round_trip() {
        round_trip(
            &MailSettings {
                on_success: vec!["viewers".into(), "finance@example.com".into()],
                on_failure: vec!["owner".into()],
                set_by: Some("bob".into()),
                revision: 3,
                variant: None,
                own: None,
            },
            json!({"on_success": ["viewers", "finance@example.com"],
                   "on_failure": ["owner"], "set_by": "bob", "revision": 3}),
        );
        round_trip(
            &MailSettings {
                on_success: Vec::new(),
                on_failure: Vec::new(),
                set_by: None,
                revision: 0,
                variant: Some("apac".into()),
                own: Some(false),
            },
            json!({"on_success": [], "on_failure": [], "set_by": null, "revision": 0,
                   "variant": "apac", "own": false}),
        );
        let set: SetMailSettings =
            serde_json::from_value(json!({"on_failure": ["owner"]})).unwrap();
        assert!(set.on_success.is_empty());
        refuses_unknown::<SetMailSettings>(json!({"on_success": []}));
        refuses_unknown::<SetMailOff>(json!({"off": true}));
        refuses_unknown::<TestMail>(json!({"to": "a@example.com"}));
        round_trip(
            &TestMailResult {
                accepted: false,
                answer: None,
                error: Some("connection refused".into()),
            },
            json!({"accepted": false, "error": "connection refused"}),
        );
        // A misspelt query is refused, not read as the space's own.
        refuses_unknown::<MailQuery>(json!({"variant": "apac"}));
        assert_eq!(variant_if_match("apac", 1), "apac:1");
        for (value, read) in [
            ("apac:1", Some(("apac", 1))),
            ("\"emea:12\"", Some(("emea", 12))),
            ("1", None),
            (":1", None),
            ("apac:", None),
            ("apac:x", None),
            ("apac:-1", None),
        ] {
            assert_eq!(parse_variant_if_match(value), read, "{value}");
        }
        assert_eq!(
            mail_path(&"sales-report".parse().unwrap()),
            "/api/v1/spaces/sales-report/mail"
        );
    }
}
