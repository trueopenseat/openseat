//! The Git source of a space (stage 2b): the repository, ref and directory
//! a deployment from a source fetches, and the rules each part follows.

use super::{Method, Route, Timestamp, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/source`. `collaborator`, scope `read`. Answers `200`
/// with [`Source`], or `409` `source.not_set`.
pub const GET: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/source");

/// `PUT /spaces/{name}/source`. `collaborator`, scope `deploy`, and a token
/// from a sign-in in person within the last 15 minutes. Body [`SetSource`];
/// answers `200` with [`Source`]. Refused with `400` `source.invalid`, `400`
/// `integration.kind_mismatch`, `409` `source.connection_missing` or `403`
/// `auth.recent_signin_required`; with `follow`, also `409`
/// `source.follow_disabled` and `source.follow_owner_integration` (stage
/// 3a).
pub const PUT: Route = Route::new(Method::Put, "/api/v1/spaces/{name}/source");

/// `DELETE /spaces/{name}/source/follow`. `collaborator`, scope `deploy`.
/// Turns following off; answers `200` with [`Source`], or `409`
/// `source.not_set`.
pub const UNFOLLOW: Route = Route::new(Method::Delete, "/api/v1/spaces/{name}/source/follow");

/// `DELETE /spaces/{name}/source`. `collaborator`, scope `deploy`. Answers
/// `204`.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/spaces/{name}/source");

pub fn source_path(space: &SpaceName) -> String {
    path(&GET, &[space.as_str()])
}

/// The path that turns following off.
pub fn unfollow_path(space: &SpaceName) -> String {
    path(&UNFOLLOW, &[space.as_str()])
}

/// The longest repository, ref and path.
pub const MAX_PART_LEN: usize = 255;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub integration: String,
    pub repository: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub path: String,
    /// The name of the user who set it last: with `follow`, the person
    /// whose account polls and deploys.
    pub set_by: String,
    pub set_at: Timestamp,
    /// Whether the space follows the source: deploys when the ref moves
    /// (stage 3a).
    #[serde(default)]
    pub follow: bool,
    /// The commit last tried, by following or by a person.
    #[serde(default)]
    pub tried_commit: Option<String>,
    /// How often it was tried.
    #[serde(default)]
    pub tries: u32,
    /// Whether it will not be tried again by following.
    #[serde(default)]
    pub tried_given_up: bool,
    /// Why following stopped, while it is off because it stopped.
    #[serde(default)]
    pub stopped_reason: Option<FollowStop>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSource {
    pub integration: String,
    pub repository: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    #[serde(default = "root")]
    pub path: String,
    /// Follow the ref: deploy, with the caller's account, whenever it
    /// moves. Setting a source without it turns following off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow: bool,
}

/// Why following stopped (stage 3a, C13).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowStop {
    /// The source owner's account is disabled, or has neither the
    /// `collaborator` nor the `owner` role on the space.
    OwnerLostAccess,
    /// The source owner has no connection in state `ok` to the source's
    /// integration.
    ConnectionMissing,
    /// The source owner did not sign in, in person, within
    /// `sources.follow_max_idle`.
    OwnerInactive,
    /// A person rolled the space back or deployed an uploaded bundle.
    Superseded,
    /// A person turned it off with `openseat source unfollow`.
    Unfollowed,
}

impl FollowStop {
    pub const ALL: [FollowStop; 5] = [
        FollowStop::OwnerLostAccess,
        FollowStop::ConnectionMissing,
        FollowStop::OwnerInactive,
        FollowStop::Superseded,
        FollowStop::Unfollowed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            FollowStop::OwnerLostAccess => "owner_lost_access",
            FollowStop::ConnectionMissing => "connection_missing",
            FollowStop::OwnerInactive => "owner_inactive",
            FollowStop::Superseded => "superseded",
            FollowStop::Unfollowed => "unfollowed",
        }
    }

    pub fn parse(text: &str) -> Option<FollowStop> {
        Self::ALL.into_iter().find(|r| r.as_str() == text)
    }

    /// What `openseat source show` says about it.
    pub const fn explain(self) -> &'static str {
        match self {
            FollowStop::OwnerLostAccess => {
                "the person who set it up is disabled or can no longer deploy to the space"
            }
            FollowStop::ConnectionMissing => {
                "the person who set it up has no working connection to the integration"
            }
            FollowStop::OwnerInactive => {
                "the person who set it up has not signed in for longer than the Hub allows"
            }
            FollowStop::Superseded => "a person rolled the space back or deployed a bundle",
            FollowStop::Unfollowed => "a person turned it off",
        }
    }
}

fn root() -> String {
    ".".to_owned()
}

/// What the caller of a deployment from a source expects the space's
/// source to be (B7): the integration, whose connection fetches, as well
/// as the repository, ref and path.
///
/// `integration` is optional only so that the Hub can answer a CLI older
/// than it with a clear message: a deployment that does not name it is
/// refused with `400` `request.invalid`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<String>,
    pub repository: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub path: String,
}

/// Where a deployment, and the version it made, came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployedSource {
    pub repository: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub commit: String,
}

/// Segments of letters, digits, `.`, `_` and `-`, none empty, none `.` or
/// `..`.
fn segments_ok(text: &str) -> bool {
    text.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

/// Whether `text` is a repository of the template: `owner/name` for
/// GitHub (`groups` false), a project path of one or more groups and a
/// name for GitLab.
pub fn repository_problem(text: &str, groups: bool) -> Option<String> {
    if text.is_empty() || text.len() > MAX_PART_LEN {
        return Some(format!(
            "the repository must have 1 to {MAX_PART_LEN} characters"
        ));
    }
    if !segments_ok(text) {
        return Some(
            "the repository is made of parts of letters, digits, `.`, `_` and `-`, joined by \
             `/`; no part may be empty, `.` or `..`"
                .to_owned(),
        );
    }
    let parts = text.split('/').count();
    if !groups && parts != 2 {
        return Some("a GitHub repository is written `owner/name`".to_owned());
    }
    if groups && parts < 2 {
        return Some("a GitLab project is written `group/name`, with any subgroups".to_owned());
    }
    None
}

/// Whether `text` is a branch or tag name the Hub accepts.
pub fn ref_problem(text: &str) -> Option<String> {
    if text.is_empty() || text.len() > MAX_PART_LEN {
        return Some(format!("the ref must have 1 to {MAX_PART_LEN} characters"));
    }
    if !text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        return Some(
            "the ref is a branch or tag name of letters, digits, `.`, `_`, `-` and `/`".to_owned(),
        );
    }
    if text.starts_with('-') {
        return Some("the ref must not begin with `-`".to_owned());
    }
    if text.starts_with("refs/") {
        return Some(
            "give the branch or tag name without `refs/`; a branch is looked for first, then \
             a tag"
                .to_owned(),
        );
    }
    if text.contains("..") {
        return Some("the ref must not contain `..`".to_owned());
    }
    if text.split('/').any(str::is_empty) {
        return Some("the ref must not have an empty part between `/`".to_owned());
    }
    if text.split('/').any(|part| part == ".") {
        return Some("no part of the ref between `/` may be `.`".to_owned());
    }
    let hex = text.bytes().all(|b| b.is_ascii_hexdigit());
    if hex && (text.len() == 40 || text.len() == 64) {
        return Some(
            "a commit id is not accepted; give a branch or a tag (a service may serve commits \
             that belong to no branch of the repository)"
                .to_owned(),
        );
    }
    None
}

/// Whether `text` is a directory inside the repository: `.` for its root.
pub fn path_problem(text: &str) -> Option<String> {
    if text == "." {
        return None;
    }
    if text.is_empty() || text.len() > MAX_PART_LEN {
        return Some(format!("the path must have 1 to {MAX_PART_LEN} characters"));
    }
    if text.starts_with('/') {
        return Some("the path is inside the repository and must not begin with `/`".to_owned());
    }
    if !segments_ok(text) {
        return Some(
            "the path is made of parts of letters, digits, `.`, `_` and `-`, joined by `/`; no \
             part may be empty, `.` or `..` (the root is `.`)"
                .to_owned(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_follow_the_segment_rule_of_their_template() {
        for good in ["acme/analytics", "a-b/c.d_e", "A1/b2"] {
            assert_eq!(repository_problem(good, false), None, "{good}");
        }
        for good in ["group/project", "group/sub/project", "g/s/t/u"] {
            assert_eq!(repository_problem(good, true), None, "{good}");
        }
        for bad in [
            "",
            "acme",
            "acme/x/y",
            "acme//x",
            "/acme/x",
            "acme/x/",
            "acme/..",
            "./x",
            "acme/x y",
            "acme/x%2F",
            "acme/x?y",
            "acme/é",
            "acme/.",
            ".",
        ] {
            assert!(repository_problem(bad, false).is_some(), "{bad:?}");
        }
        for bad in ["g/./p", "./g/p", "g/p/."] {
            assert!(repository_problem(bad, true).is_some(), "{bad:?}");
        }
        assert!(repository_problem("project", true).is_some());
        assert!(repository_problem("g//p", true).is_some());
        let long = format!("a/{}", "b".repeat(254));
        assert!(repository_problem(&long, false).is_some());
        let fits = format!("a/{}", "b".repeat(253));
        assert_eq!(repository_problem(&fits, false), None);
    }

    #[test]
    fn refs_are_branch_or_tag_names_and_never_commit_ids() {
        for good in ["main", "release/1.2", "v1.0.0", "feature_x-y", "a.b"] {
            assert_eq!(ref_problem(good), None, "{good}");
        }
        for bad in [
            "",
            "-main",
            "refs/heads/main",
            "a..b",
            "a//b",
            "/main",
            "main/",
            "ma in",
            "main~1",
            "main^",
            "@{-1}",
            "x:y",
            ".",
            "./main",
            "release/.",
            "a/./b",
            &"a".repeat(256),
            "0123456789abcdef0123456789abcdef01234567",
            &"ab".repeat(32),
        ] {
            assert!(ref_problem(bad).is_some(), "{bad:?}");
        }
        // A short hexadecimal name may be a branch.
        assert_eq!(ref_problem("deadbeef"), None);
    }

    #[test]
    fn paths_are_directories_inside_the_repository() {
        for good in [".", "dashboard", "apps/sales", "a.b/c_d-e"] {
            assert_eq!(path_problem(good), None, "{good}");
        }
        for bad in [
            "",
            "/",
            "/dashboard",
            "a//b",
            "a/../b",
            "..",
            "./a",
            "a/",
            "a b",
            "a/.",
            "a/./b",
            "./",
        ] {
            assert!(path_problem(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn follow_is_off_unless_asked_and_stop_reasons_round_trip() {
        let set: SetSource =
            serde_json::from_str(r#"{"integration":"github","repository":"a/b","ref":"main"}"#)
                .unwrap();
        assert!(!set.follow);
        assert!(!serde_json::to_string(&set).unwrap().contains("follow"));
        for reason in FollowStop::ALL {
            assert_eq!(FollowStop::parse(reason.as_str()), Some(reason));
            assert_eq!(
                serde_json::to_string(&reason).unwrap(),
                format!("\"{}\"", reason.as_str())
            );
        }
        assert_eq!(FollowStop::parse("left"), None);
    }

    #[test]
    fn a_source_is_written_with_ref_as_its_field_name() {
        let set: SetSource =
            serde_json::from_str(r#"{"integration":"github","repository":"a/b","ref":"main"}"#)
                .unwrap();
        assert_eq!(set.git_ref, "main");
        assert_eq!(set.path, ".");
        let text = serde_json::to_string(&DeployedSource {
            repository: "a/b".into(),
            git_ref: "main".into(),
            commit: "c".into(),
        })
        .unwrap();
        assert_eq!(text, r#"{"repository":"a/b","ref":"main","commit":"c"}"#);
    }

    #[test]
    fn an_expected_source_names_its_integration_and_may_omit_it_only_from_an_old_cli() {
        let new: ExpectedSource = serde_json::from_str(
            r#"{"integration":"github","repository":"a/b","ref":"main","path":"."}"#,
        )
        .unwrap();
        assert_eq!(new.integration.as_deref(), Some("github"));
        let old: ExpectedSource =
            serde_json::from_str(r#"{"repository":"a/b","ref":"main","path":"."}"#).unwrap();
        assert_eq!(old.integration, None);
    }
}
