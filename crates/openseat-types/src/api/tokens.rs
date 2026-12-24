//! API tokens.

use super::roles::{check_role_name, is_uuid_text};
use super::{Method, QueryBuilder, Route, Timestamp, path};
use crate::id::{SpaceName, TokenId};
use crate::permissions::{Kind, Perm, RoleKind, seeded};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// `GET /tokens`. Any role, scope `read`: the caller's own tokens. Query
/// [`TokenListQuery`]; answers `200` with a page of [`Token`].
pub const LIST: Route = Route::new(Method::Get, "/api/v1/tokens");

/// `GET /tokens/{id}`. Own tokens; another account's needs
/// `server.tokens.manage`, and is otherwise answered as one that does not
/// exist. Answers `200` with a [`TokenShown`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/tokens/{id}");

/// `POST /tokens`. Body [`CreateToken`]; answers `201` with the [`Token`],
/// including its value. A token cannot create one with a scope it lacks.
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/tokens");

/// `DELETE /tokens/{id}`. Own tokens; `admin` for others'. Answers `204`.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/tokens/{id}");

/// The path of one token.
pub fn token_path(id: TokenId) -> String {
    path(&DELETE, &[&id.to_string()])
}

/// What a token may do. Written as `read`, `deploy`, `run`, `admin`, or
/// `deploy:<space>` and `run:<space>` for a token that may deploy to, or
/// start runs of, that space only.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TokenScope {
    /// Read what its user may read.
    Read,
    /// Deploy and change spaces: every space its user may, or only one.
    Deploy { space: Option<SpaceName> },
    /// Start and cancel runs: of every space its user may, or of only one.
    /// It does not deploy.
    Run { space: Option<SpaceName> },
    /// Everything the account may do. Only for accounts that hold a server
    /// permission.
    Admin,
}

impl TokenScope {
    /// `deploy` for every space.
    pub const DEPLOY: TokenScope = TokenScope::Deploy { space: None };

    /// `run` for every space.
    pub const RUN: TokenScope = TokenScope::Run { space: None };

    /// Whether a token with `held` may make a request that needs `needed`
    /// on `space` (`None` for a request about no space). `admin` covers
    /// everything; `deploy` and `run` cover `read` only where they apply.
    /// Neither of `deploy` and `run` covers the other.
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
}

/// The scope a route asks for, in the brackets of the specification's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Needed {
    Read,
    Deploy,
    /// Start and cancel runs.
    Run,
    Admin,
}

impl fmt::Display for TokenScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenScope::Read => f.write_str("read"),
            TokenScope::Admin => f.write_str("admin"),
            TokenScope::Deploy { space: None } => f.write_str("deploy"),
            TokenScope::Deploy { space: Some(name) } => write!(f, "deploy:{name}"),
            TokenScope::Run { space: None } => f.write_str("run"),
            TokenScope::Run { space: Some(name) } => write!(f, "run:{name}"),
        }
    }
}

/// A text that is not a scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidScope(pub String);

impl fmt::Display for InvalidScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not a scope; use `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` \
             or `admin`",
            self.0
        )
    }
}

impl std::error::Error for InvalidScope {}

impl FromStr for TokenScope {
    type Err = InvalidScope;

    fn from_str(s: &str) -> Result<Self, InvalidScope> {
        match s {
            "read" => Ok(TokenScope::Read),
            "admin" => Ok(TokenScope::Admin),
            "deploy" => Ok(TokenScope::DEPLOY),
            "run" => Ok(TokenScope::RUN),
            _ => {
                let limited = |prefix: &str| -> Option<SpaceName> {
                    s.strip_prefix(prefix).and_then(|name| name.parse().ok())
                };
                if let Some(space) = limited("deploy:") {
                    Ok(TokenScope::Deploy { space: Some(space) })
                } else if let Some(space) = limited("run:") {
                    Ok(TokenScope::Run { space: Some(space) })
                } else {
                    Err(InvalidScope(s.to_owned()))
                }
            }
        }
    }
}

impl Serialize for TokenScope {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TokenScope {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// The most entries the scope of one token may hold (AC-39).
pub const MAX_SCOPE_ENTRIES: usize = 32;

/// The longest entry of a token's scope, in bytes (AC-39).
pub const MAX_SCOPE_ENTRY_BYTES: usize = 128;

/// The most of a refused text that an error repeats, in characters.
const SHOWN_CHARS: usize = 40;

/// One entry of a token's scope (design `roles.md`, §5): a legacy word, a
/// permission, or a role. A permission or a space role may name one space.
///
/// Ordered so that a token of legacy words is stored in today's order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScopeEntry {
    Word(TokenScope),
    Perm {
        perm: Perm,
        space: Option<SpaceName>,
    },
    /// `role` is a name in a request or answer, and a key when stored.
    SpaceRole {
        role: String,
        space: Option<SpaceName>,
    },
    ServerRole {
        role: String,
    },
}

impl ScopeEntry {
    /// The form a person writes: a role by name. A UUID is not a name.
    pub fn parse_asked(text: &str) -> Result<ScopeEntry, ScopeEntryError> {
        // The seeded words are names too. One of the wrong kind is a name
        // that no role has, which the Hub says when it looks it up.
        Self::parse(text, |_, role| {
            check_role_name(role).is_ok()
                || [RoleKind::Server, RoleKind::Space, RoleKind::Galaxy]
                    .into_iter()
                    .any(|kind| seeded(kind, role).is_some())
        })
    }

    /// The stored form: a role by key (a seeded word or a UUID).
    pub fn parse_stored(text: &str) -> Result<ScopeEntry, ScopeEntryError> {
        Self::parse(text, |kind, role| {
            seeded(kind, role).is_some() || is_uuid_text(role)
        })
    }

    fn parse(
        text: &str,
        is_role: impl Fn(RoleKind, &str) -> bool,
    ) -> Result<ScopeEntry, ScopeEntryError> {
        let refuse = |why: &str| ScopeEntryError::new(text, why);
        if text.len() > MAX_SCOPE_ENTRY_BYTES {
            return Err(refuse("it is longer than 128 bytes"));
        }
        let (head, space) = match text.split_once(':') {
            Some((head, rest)) => (head, Some(rest)),
            None => (text, None),
        };
        let parse_space = |name: &str| -> Result<SpaceName, ScopeEntryError> {
            name.parse()
                .map_err(|_| refuse("what follows the last `:` is not a space name"))
        };
        let kind = match head {
            "space-role" => Some(RoleKind::Space),
            "server-role" => Some(RoleKind::Server),
            _ => None,
        };
        if let Some(kind) = kind {
            let rest = space.unwrap_or_default();
            let (role, space) = match rest.split_once(':') {
                Some((role, name)) => (role, Some(name)),
                None => (rest, None),
            };
            if !is_role(kind, role) {
                return Err(refuse("it names no role"));
            }
            return match (kind, space) {
                (RoleKind::Space, space) => Ok(ScopeEntry::SpaceRole {
                    role: role.to_owned(),
                    space: space.map(parse_space).transpose()?,
                }),
                (RoleKind::Server, None) => Ok(ScopeEntry::ServerRole {
                    role: role.to_owned(),
                }),
                (RoleKind::Server, Some(_)) => Err(refuse("a server role takes no space")),
                // No head above names one: entries for galaxies are part B.
                (RoleKind::Galaxy, _) => Err(refuse("it has none of the forms")),
            };
        }
        if head.starts_with("galaxy.") {
            // The permission may exist, and no entry holds it (GX-55).
            return Err(refuse(
                "a token entry cannot hold a permission of galaxies; the words `read` and \
                 `deploy` give them",
            ));
        }
        if ["space.", "server.", "account."]
            .iter()
            .any(|prefix| head.starts_with(prefix))
        {
            let perm: Perm = head.parse().map_err(|_| refuse("no such permission"))?;
            let space = space.map(parse_space).transpose()?;
            if space.is_some() && perm.kind() != Kind::Space && perm != Perm::ServerSpacesCreate {
                return Err(refuse("this permission takes no space"));
            }
            return Ok(ScopeEntry::Perm { perm, space });
        }
        text.parse()
            .map(ScopeEntry::Word)
            .map_err(|_| refuse("it has none of the forms"))
    }

    /// Whether the entry is a legacy word.
    pub fn is_word(&self) -> bool {
        matches!(self, ScopeEntry::Word(_))
    }

    /// The role a role entry names: its kind, and its name or key.
    pub fn role(&self) -> Option<(RoleKind, &str)> {
        match self {
            ScopeEntry::SpaceRole { role, .. } => Some((RoleKind::Space, role)),
            ScopeEntry::ServerRole { role } => Some((RoleKind::Server, role)),
            ScopeEntry::Word(_) | ScopeEntry::Perm { .. } => None,
        }
    }

    /// The same entry with another name or key for its role. An entry that
    /// names no role is returned as it is.
    pub fn with_role(self, role: String) -> ScopeEntry {
        match self {
            ScopeEntry::SpaceRole { space, .. } => ScopeEntry::SpaceRole { role, space },
            ScopeEntry::ServerRole { .. } => ScopeEntry::ServerRole { role },
            other => other,
        }
    }

    /// The one space the entry is limited to.
    pub fn space(&self) -> Option<&SpaceName> {
        match self {
            ScopeEntry::Word(TokenScope::Deploy { space } | TokenScope::Run { space })
            | ScopeEntry::Perm { space, .. }
            | ScopeEntry::SpaceRole { space, .. } => space.as_ref(),
            ScopeEntry::Word(TokenScope::Read | TokenScope::Admin)
            | ScopeEntry::ServerRole { .. } => None,
        }
    }
}

impl From<TokenScope> for ScopeEntry {
    fn from(word: TokenScope) -> ScopeEntry {
        ScopeEntry::Word(word)
    }
}

impl fmt::Display for ScopeEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScopeEntry::Word(word) => return word.fmt(f),
            ScopeEntry::Perm { perm, .. } => f.write_str(perm.name())?,
            ScopeEntry::SpaceRole { role, .. } => write!(f, "space-role:{role}")?,
            ScopeEntry::ServerRole { role } => write!(f, "server-role:{role}")?,
        }
        match self.space() {
            Some(space) => write!(f, ":{space}"),
            None => Ok(()),
        }
    }
}

/// A text that is not a scope entry. Its text says what is wrong and what
/// forms exist. Of the refused input it holds at most 40 characters, without
/// control characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeEntryError(String);

impl ScopeEntryError {
    fn new(input: &str, why: &str) -> ScopeEntryError {
        let shown: String = input
            .chars()
            .filter(|c| !c.is_control())
            .take(SHOWN_CHARS)
            .collect();
        ScopeEntryError(format!(
            "`{shown}` is not a scope entry: {why}. Use `read`, `deploy[:<space>]`, \
             `run[:<space>]`, `admin`, a permission such as `space.logs.read[:<space>]`, \
             `space-role:<role>[:<space>]` or `server-role:<role>`"
        ))
    }
}

impl fmt::Display for ScopeEntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScopeEntryError {}

/// The form of a token's value (stage 3b, §7).
///
/// `hub` is `ost_` and 43 characters of base64url, good everywhere the
/// scopes allow. `connect` is 32 letters and digits, the only shape Posit
/// Connect's clients accept; it works only on the routes of the Connect
/// extension.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenForm {
    #[default]
    Hub,
    Connect,
    /// The dashboard's token: bound to a sign-in session, ten minutes,
    /// replaced by renewal; it may do only what the table of the API says
    /// (`auth/dashboard-token`). It is never made by `POST /tokens`.
    Dashboard,
}

impl TokenForm {
    pub const fn as_str(self) -> &'static str {
        match self {
            TokenForm::Hub => "hub",
            TokenForm::Connect => "connect",
            TokenForm::Dashboard => "dashboard",
        }
    }

    /// Whether this is the default form, for leaving it out of JSON.
    pub fn is_hub(&self) -> bool {
        *self == TokenForm::Hub
    }
}

impl fmt::Display for TokenForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TokenForm {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "hub" => Ok(TokenForm::Hub),
            "connect" => Ok(TokenForm::Connect),
            "dashboard" => Ok(TokenForm::Dashboard),
            _ => Err(format!(
                "`{s}` is not a token form; use `hub`, `connect` or `dashboard`"
            )),
        }
    }
}

/// The length of a token value of the `connect` form.
pub const CONNECT_TOKEN_LEN: usize = 32;

/// Whether a value has the shape of a `connect` token: exactly 32 ASCII
/// letters and digits. Such a value never holds `_`, so it is never taken
/// for an `ost_` or `osc_` value.
pub fn is_connect_token_shape(value: &str) -> bool {
    value.len() == CONNECT_TOKEN_LEN && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    pub id: TokenId,
    /// The name of the user it belongs to.
    pub user: String,
    pub label: String,
    /// The form of its value. Absent in answers of a Hub before stage 3b.
    #[serde(default)]
    pub form: TokenForm,
    /// The legacy words among the entries. An older command line reads
    /// these alone.
    pub scopes: Vec<TokenScope>,
    /// Every entry of the scope as text, a role by its name now. Absent
    /// from an older Hub: then `scopes` is all there is.
    #[serde(default)]
    pub entries: Vec<String>,
    pub expires_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
    pub created_at: Timestamp,
    /// The token value. Present only in the answer that created it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

impl Token {
    /// The entries as text: `entries`, or the words where an older Hub
    /// sent none.
    pub fn entry_texts(&self) -> Vec<String> {
        if self.entries.is_empty() {
            self.scopes.iter().map(TokenScope::to_string).collect()
        } else {
            self.entries.clone()
        }
    }
}

/// The most spaces one entry of a [`TokenShown`] names.
pub const MAX_SHOWN_SPACES: usize = 100;

/// A token and what each entry of its scope gives now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenShown {
    #[serde(flatten)]
    pub token: Token,
    pub gives: Vec<EntryGives>,
}

/// What one entry gives now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryGives {
    pub entry: String,
    /// The role the entry names is deleted: it gives nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub role_deleted: bool,
    /// What the entry gives, sorted; `["*"]` for `admin`.
    pub permissions: Vec<String>,
    /// Those the account holds now, in at least one place the entry covers.
    pub held: Vec<String>,
    /// Where a space permission of the entry counts now: at most 100, by
    /// name, and only spaces the asking credential may open.
    pub spaces: Vec<SpaceName>,
    /// Those not named here.
    pub spaces_more: u64,
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Token")
            .field("id", &self.id)
            .field("user", &self.user)
            .field("label", &self.label)
            .field("form", &self.form)
            .field("scopes", &self.scopes)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Another user's tokens, by user name. `admin` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

impl TokenListQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("limit", self.limit.as_ref())
            .opt("after", self.after.as_ref())
            .opt("user", self.user.as_ref())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateToken {
    pub label: String,
    /// Scope entries as text, at least one for the `hub` form. For the
    /// `connect` form, empty means `deploy`; otherwise `deploy`, or `read`
    /// with `deploy:<space>`. The Hub says which text is no entry.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The form of the value; `hub` when absent.
    #[serde(default, skip_serializing_if = "TokenForm::is_hub")]
    pub form: TokenForm,
    /// When absent, 30 days from now for the `hub` form and 90 days for
    /// the `connect` form. Never later than `auth.token_max_lifetime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// Create it for another user, by name. `admin` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    fn space(name: &str) -> SpaceName {
        name.parse().unwrap()
    }

    #[test]
    fn scopes_are_written_as_short_texts() {
        round_trip(&TokenScope::Read, json!("read"));
        round_trip(&TokenScope::DEPLOY, json!("deploy"));
        round_trip(&TokenScope::Admin, json!("admin"));
        round_trip(&TokenScope::RUN, json!("run"));
        round_trip(
            &TokenScope::Run {
                space: Some(space("weekly-report")),
            },
            json!("run:weekly-report"),
        );
        round_trip(
            &TokenScope::Deploy {
                space: Some(space("sales-dashboard")),
            },
            json!("deploy:sales-dashboard"),
        );
    }

    #[test]
    fn a_text_that_is_not_a_scope_is_refused() {
        for bad in [
            "",
            "Read",
            "Run",
            "run:",
            "run:Not_A_Name",
            "deploy:",
            "deploy:Not_A_Name",
            "deploy:a:b",
            "read:x",
            "admin ",
            "deploy:*",
        ] {
            assert!(bad.parse::<TokenScope>().is_err(), "{bad}");
        }
        assert!(serde_json::from_value::<TokenScope>(json!(["read"])).is_err());
    }

    const UUID: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";

    #[test]
    fn every_form_of_an_entry_reads_and_writes_the_same() {
        // Each row of the table of AC-30, with and without its space.
        let mut forms: Vec<String> = [
            "read",
            "deploy",
            "deploy:sales",
            "run",
            "run:sales",
            "admin",
            "space.logs.read",
            "space.logs.read:sales",
            "server.users.read",
            "server.spaces.create",
            "server.spaces.create:sales",
            "account.tokens",
            "space-role:log-reader",
            "space-role:log-reader:sales",
            "space-role:owner:sales",
            "server-role:account-manager",
            "server-role:admin",
        ]
        .map(str::to_owned)
        .to_vec();
        for text in &forms {
            let asked = ScopeEntry::parse_asked(text).unwrap();
            assert_eq!(asked.to_string(), *text);
        }
        // The stored form names a role by key: a seeded word or a UUID.
        forms.retain(|f| !f.contains("log-reader") && !f.contains("account-manager"));
        forms.extend([
            format!("space-role:{UUID}"),
            format!("space-role:{UUID}:sales"),
            format!("server-role:{UUID}"),
        ]);
        for text in &forms {
            let stored = ScopeEntry::parse_stored(text).unwrap();
            assert_eq!(stored.to_string(), *text);
        }
        assert!(ScopeEntry::parse_asked(&format!("space-role:{UUID}")).is_err());
        assert!(ScopeEntry::parse_stored("space-role:log-reader").is_err());
        assert!(ScopeEntry::parse_stored("server-role:owner").is_err());
        assert!(ScopeEntry::parse_stored("space-role:admin").is_err());
        let longest = format!("space-role:{UUID}:{}", "a".repeat(63));
        assert!(longest.len() <= MAX_SCOPE_ENTRY_BYTES);
        assert!(ScopeEntry::parse_stored(&longest).is_ok());

        let entry = ScopeEntry::parse_asked("space-role:log-reader:sales").unwrap();
        assert!(!entry.is_word());
        assert_eq!(entry.role(), Some((RoleKind::Space, "log-reader")));
        assert_eq!(entry.space(), Some(&space("sales")));
        assert_eq!(
            entry.with_role(UUID.to_owned()).to_string(),
            format!("space-role:{UUID}:sales")
        );
        let word = ScopeEntry::from(TokenScope::RUN);
        assert!(word.is_word() && word.role().is_none() && word.space().is_none());
        assert_eq!(word.clone().with_role("x".to_owned()), word);

        // Words sort as they do today, before every new form.
        let mut entries: Vec<ScopeEntry> =
            ["space.open", "run", "server-role:admin", "deploy", "read"]
                .iter()
                .map(|t| ScopeEntry::parse_asked(t).unwrap())
                .collect();
        entries.sort();
        let texts: Vec<String> = entries.iter().map(ToString::to_string).collect();
        assert_eq!(
            texts,
            ["read", "deploy", "run", "space.open", "server-role:admin"]
        );
    }

    #[test]
    fn what_is_no_entry_is_refused() {
        let long = format!("space.open:{}", "a".repeat(118));
        assert_eq!(long.len(), 129);
        for bad in [
            "",
            " read",
            "read:sales",
            "admin:sales",
            "space.nope",
            "galaxy.open",
            "account.read:sales",
            "server.users.read:sales",
            "server-role:x:sales",
            "space-role:",
            "space-role::sales",
            "space.open:",
            "space.open:a:b",
            "SPACE.OPEN",
            "password_change",
            "*",
            long.as_str(),
        ] {
            assert!(ScopeEntry::parse_asked(bad).is_err(), "{bad}");
            assert!(ScopeEntry::parse_stored(bad).is_err(), "{bad}");
        }
        assert!(ScopeEntry::parse_asked("server.spaces.create:sales").is_ok());
        assert!(ScopeEntry::parse_stored("server.spaces.create:sales").is_ok());
        let input = format!("\u{1b}[31m\n{}", "z".repeat(100));
        for error in [
            ScopeEntry::parse_asked(&input).unwrap_err(),
            ScopeEntry::parse_stored(&input).unwrap_err(),
        ] {
            let text = error.to_string();
            assert!(!text.chars().any(char::is_control), "{text:?}");
            // `[31m` and 36 `z` are the 40 characters.
            assert!(text.contains(&format!("[31m{}", "z".repeat(36))), "{text}");
            assert!(!text.contains(&"z".repeat(37)), "{text}");
            assert!(text.contains("space-role:<role>"), "{text}");
        }
    }

    /// GX-55: the permission exists, and no entry may hold it.
    #[test]
    fn no_token_entry_names_a_galaxy_permission() {
        for perm in Perm::ALL.into_iter().filter(|p| p.kind() == Kind::Galaxy) {
            for text in [perm.name().to_owned(), format!("{perm}:x")] {
                for error in [
                    ScopeEntry::parse_asked(&text).unwrap_err(),
                    ScopeEntry::parse_stored(&text).unwrap_err(),
                ] {
                    let said = error.to_string();
                    assert!(said.contains("permission of galaxies"), "{said}");
                }
            }
        }
        assert!(ScopeEntry::parse_asked("galaxy.nope").is_err());
        // Those of the server are entries as any other, and take no space.
        for text in ["server.galaxies.create", "server.galaxies.manage"] {
            assert_eq!(ScopeEntry::parse_asked(text).unwrap().to_string(), text);
            assert_eq!(ScopeEntry::parse_stored(text).unwrap().to_string(), text);
            assert!(ScopeEntry::parse_asked(&format!("{text}:x")).is_err());
        }
    }

    #[test]
    fn a_limited_deploy_scope_reaches_only_its_space() {
        let limited = [TokenScope::Deploy {
            space: Some(space("one")),
        }];
        let one = space("one");
        let two = space("two");
        assert!(TokenScope::allows(&limited, Needed::Deploy, Some(&one)));
        assert!(TokenScope::allows(&limited, Needed::Read, Some(&one)));
        assert!(!TokenScope::allows(&limited, Needed::Deploy, Some(&two)));
        assert!(!TokenScope::allows(&limited, Needed::Read, Some(&two)));
        // Creating a space, or listing, is about no space.
        assert!(!TokenScope::allows(&limited, Needed::Deploy, None));
        assert!(!TokenScope::allows(&limited, Needed::Admin, Some(&one)));
    }

    #[test]
    fn the_run_scope_starts_runs_and_reads_but_never_deploys() {
        let one = space("one");
        let two = space("two");
        let run = [TokenScope::RUN];
        assert!(TokenScope::allows(&run, Needed::Run, Some(&one)));
        assert!(TokenScope::allows(&run, Needed::Read, Some(&one)));
        assert!(TokenScope::allows(&run, Needed::Read, None));
        assert!(!TokenScope::allows(&run, Needed::Deploy, Some(&one)));
        assert!(!TokenScope::allows(&run, Needed::Admin, None));
        let limited = [TokenScope::Run {
            space: Some(one.clone()),
        }];
        assert!(TokenScope::allows(&limited, Needed::Run, Some(&one)));
        assert!(TokenScope::allows(&limited, Needed::Read, Some(&one)));
        assert!(!TokenScope::allows(&limited, Needed::Run, Some(&two)));
        assert!(!TokenScope::allows(&limited, Needed::Read, Some(&two)));
        assert!(!TokenScope::allows(&limited, Needed::Run, None));
        assert!(!TokenScope::allows(&limited, Needed::Deploy, Some(&one)));
        // Deploying does not include starting runs, nor does reading.
        assert!(!TokenScope::allows(
            &[TokenScope::DEPLOY, TokenScope::Read],
            Needed::Run,
            Some(&one)
        ));
        assert!(TokenScope::allows(
            &[TokenScope::Admin],
            Needed::Run,
            Some(&one)
        ));
    }

    #[test]
    fn wider_scopes_cover_narrower_ones_and_not_the_reverse() {
        let one = space("one");
        assert!(TokenScope::allows(&[TokenScope::Read], Needed::Read, None));
        assert!(!TokenScope::allows(
            &[TokenScope::Read],
            Needed::Deploy,
            Some(&one)
        ));
        assert!(TokenScope::allows(
            &[TokenScope::DEPLOY],
            Needed::Read,
            None
        ));
        assert!(TokenScope::allows(
            &[TokenScope::DEPLOY],
            Needed::Deploy,
            Some(&one)
        ));
        assert!(!TokenScope::allows(
            &[TokenScope::DEPLOY],
            Needed::Admin,
            None
        ));
        assert!(TokenScope::allows(
            &[TokenScope::Admin],
            Needed::Admin,
            None
        ));
        assert!(TokenScope::allows(
            &[TokenScope::Admin],
            Needed::Deploy,
            Some(&one)
        ));
        assert!(!TokenScope::allows(&[], Needed::Read, None));
    }

    #[test]
    fn a_token_round_trips_and_hides_its_value_in_debug() {
        let token = Token {
            id: "0193a5b0-0000-7000-8000-000000000003".parse().unwrap(),
            user: "alice".into(),
            label: "ci".into(),
            form: TokenForm::Hub,
            scopes: vec![
                TokenScope::Read,
                TokenScope::Deploy {
                    space: Some(space("sales")),
                },
            ],
            entries: vec!["read".into(), "deploy:sales".into()],
            expires_at: ts("2026-12-29T12:00:00Z"),
            last_used_at: None,
            created_at: ts("2026-11-29T12:00:00Z"),
            value: Some("ost_secretvalue".into()),
        };
        round_trip(
            &token,
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000003", "user": "alice", "label": "ci",
                "form": "hub", "scopes": ["read", "deploy:sales"],
                "entries": ["read", "deploy:sales"], "expires_at": "2026-12-29T12:00:00.000Z",
                "last_used_at": null, "created_at": "2026-11-29T12:00:00.000Z",
                "value": "ost_secretvalue"
            }),
        );
        assert!(!format!("{token:?}").contains("ost_secretvalue"));
        let listed = Token {
            value: None,
            ..token
        };
        assert!(
            serde_json::to_value(&listed)
                .unwrap()
                .get("value")
                .is_none()
        );
    }

    #[test]
    fn creating_a_token_round_trips_and_refuses_unknown_fields() {
        let body =
            json!({"label": "ci", "scopes": ["deploy"], "expires_at": "2027-01-01T00:00:00.000Z"});
        round_trip(
            &CreateToken {
                label: "ci".into(),
                scopes: vec!["deploy".to_owned()],
                form: TokenForm::Hub,
                expires_at: Some(ts("2027-01-01T00:00:00Z")),
                user: None,
            },
            body.clone(),
        );
        refuses_unknown::<CreateToken>(body);
        // The body takes any text; the Hub refuses what is no scope entry.
        let body: CreateToken =
            serde_json::from_value(json!({"label": "ci", "scopes": ["root"]})).unwrap();
        assert_eq!(body.scopes, ["root"]);
    }

    #[test]
    fn token_paths_and_queries() {
        let id: TokenId = "0193a5b0-0000-7000-8000-000000000003".parse().unwrap();
        assert_eq!(
            token_path(id),
            "/api/v1/tokens/0193a5b0-0000-7000-8000-000000000003"
        );
        let q = TokenListQuery {
            user: Some("bob".into()),
            ..TokenListQuery::default()
        };
        assert_eq!(q.to_query(), "?user=bob");
        refuses_unknown::<TokenListQuery>(json!({"user": "bob"}));
    }

    #[test]
    fn a_connect_token_has_32_letters_and_digits_and_its_form_is_named() {
        assert!(is_connect_token_shape("aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09"));
        for bad in [
            "",
            "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ0",
            "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09a",
            "ost_aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
            "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ0_",
            "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ0é",
        ] {
            assert!(!is_connect_token_shape(bad), "{bad}");
        }
        round_trip(&TokenForm::Connect, json!("connect"));
        assert_eq!("hub".parse(), Ok(TokenForm::Hub));
        assert!("Connect".parse::<TokenForm>().is_err());
        // A body without a form asks for the `hub` form; one with it says so.
        let body: CreateToken = serde_json::from_value(json!({"label": "x"})).unwrap();
        assert_eq!(body.form, TokenForm::Hub);
        assert!(body.scopes.is_empty());
        let body = json!({"label": "rstudio", "scopes": [], "form": "connect"});
        round_trip(
            &CreateToken {
                label: "rstudio".into(),
                scopes: vec![],
                form: TokenForm::Connect,
                expires_at: None,
                user: None,
            },
            body,
        );
    }

    #[test]
    fn a_token_of_an_older_hub_shows_its_words() {
        let token: Token = serde_json::from_value(serde_json::json!({
            "id": TokenId::new(), "user": "ada", "label": "ci", "scopes": ["read", "deploy"],
            "expires_at": "2027-01-01T00:00:00Z", "last_used_at": null,
            "created_at": "2026-12-23T00:00:00Z"
        }))
        .unwrap();
        assert_eq!(token.entry_texts(), ["read", "deploy"]);
    }

    #[test]
    fn an_older_reader_reads_a_token_with_new_entries() {
        #[derive(Deserialize)]
        struct Older {
            scopes: Vec<TokenScope>,
        }
        let answer = serde_json::json!({
            "id": TokenId::new(), "user": "ada", "label": "ci", "scopes": ["read"],
            "entries": ["read", "space-role:log-reader:sales"],
            "expires_at": "2027-01-01T00:00:00Z", "last_used_at": null,
            "created_at": "2026-12-23T00:00:00Z"
        });
        let older: Older = serde_json::from_value(answer.clone()).unwrap();
        assert_eq!(older.scopes, [TokenScope::Read]);
        let token: Token = serde_json::from_value(answer).unwrap();
        assert_eq!(token.entry_texts(), ["read", "space-role:log-reader:sales"]);
    }
}
