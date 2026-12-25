//! Custom domains: host names of the organisation's choosing at which a
//! space is served, beside the addresses made from names.
//!
//! This module holds the rules that do not need the Hub: the form of a
//! name, the server setting `content.custom_domains`, and which names a
//! certificate covers.

use crate::error::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The longest host name.
pub const MAX_LEN: usize = 253;

/// The first labels an owner may not attach under a suffix list, unless
/// the operator lists others.
pub const DEFAULT_RESERVED_LABELS: &[&str] =
    &["www", "mail", "login", "auth", "sso", "api", "admin", "hub"];

/// A host name a space can be served at: lower case, in its ASCII form,
/// with at least two labels and no wildcard.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DomainName(String);

impl DomainName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first label, such as `sales` of `sales.apps.example.com`.
    pub fn first_label(&self) -> &str {
        self.0.split('.').next().unwrap_or("")
    }

    /// Whether the name is `parent` or a name below it.
    pub fn is_at_or_under(&self, parent: &str) -> bool {
        self.0 == parent || self.is_under(parent)
    }

    /// Whether the name is below `parent`, at a label boundary:
    /// `a.example.com` is under `example.com`, `badexample.com` is not.
    pub fn is_under(&self, parent: &str) -> bool {
        is_under(&self.0, parent)
    }
}

/// Whether `name` is below `parent` at a label boundary.
pub fn is_under(name: &str, parent: &str) -> bool {
    !parent.is_empty()
        && name
            .strip_suffix(parent)
            .and_then(|rest| rest.strip_suffix('.'))
            .is_some_and(|rest| !rest.is_empty())
}

impl fmt::Display for DomainName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a text is not a domain name. The message says what is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidDomain(pub String);

impl std::str::FromStr for DomainName {
    type Err = InvalidDomain;

    fn from_str(text: &str) -> Result<Self, InvalidDomain> {
        let shown: String = text.chars().take(80).collect();
        let fail = |why: &str| {
            Err(InvalidDomain(format!(
                "`{shown}` cannot be a domain: {why}"
            )))
        };
        if text.is_empty() {
            return fail("it is empty");
        }
        if text.len() > MAX_LEN {
            return fail("a host name has at most 253 characters");
        }
        if text.contains('*') {
            return fail("a wildcard cannot be attached; attach each name on its own");
        }
        if !text.is_ascii() {
            return fail("write an international name in its ASCII form, which begins with `xn--`");
        }
        if text.bytes().any(|b| b.is_ascii_uppercase()) {
            return fail("write it in lower case");
        }
        let labels: Vec<&str> = text.split('.').collect();
        if labels.len() < 2 {
            return fail("a domain has at least two labels, such as `sales.example.com`");
        }
        for label in &labels {
            let fine = !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !fine {
                return fail(
                    "each label has 1 to 63 lower-case letters, digits and `-`, and does not \
                     begin or end with `-`; there is no scheme, port, path or closing dot",
                );
            }
        }
        // An address such as `10.0.0.1` is no name.
        if labels
            .last()
            .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()))
        {
            return fail("the last label of a host name is not a number");
        }
        Ok(DomainName(text.to_owned()))
    }
}

/// `content.custom_domains`: who may attach a custom domain to a space.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CustomDomains {
    /// Nobody. The default.
    #[default]
    Off,
    /// Administrators, any name the other rules allow.
    Admin,
    /// A space's owner, names under these suffixes.
    Suffixes(Vec<String>),
}

impl CustomDomains {
    pub fn is_off(&self) -> bool {
        *self == CustomDomains::Off
    }
}

impl Serialize for CustomDomains {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            CustomDomains::Off => s.serialize_str("off"),
            CustomDomains::Admin => s.serialize_str("admin"),
            CustomDomains::Suffixes(list) => list.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for CustomDomains {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Word(String),
            List(Vec<String>),
        }
        match Form::deserialize(d)? {
            Form::Word(word) if word == "off" => Ok(CustomDomains::Off),
            Form::Word(word) if word == "admin" => Ok(CustomDomains::Admin),
            Form::Word(word) => Err(serde::de::Error::custom(format!(
                "`{word}` is not a value of content.custom_domains: give \"off\", \"admin\", or \
                 a list of domain suffixes such as [\"apps.example.com\"]"
            ))),
            Form::List(list) => Ok(CustomDomains::Suffixes(list)),
        }
    }
}

/// What a domain is checked against when it is attached.
#[derive(Clone, Copy, Debug)]
pub struct Policy<'a> {
    pub setting: &'a CustomDomains,
    /// First labels that cannot be attached under a suffix.
    pub reserved_labels: &'a [String],
    /// `server.hub_host`.
    pub hub_host: &'a str,
    /// `content.domain` in `subdomain` mode.
    pub content_domain: Option<&'a str>,
    /// `content.host` in `host` mode.
    pub content_host: Option<&'a str>,
}

impl Policy<'_> {
    /// Checks a name that `caller_is_admin` asks to attach, and returns it
    /// as a domain name.
    ///
    /// Errors: `address.domain_not_allowed` when the setting does not let
    /// the caller attach this name; `address.invalid_domain` when the text
    /// is not a domain name, or names the Hub or the content host.
    pub fn check(&self, text: &str, caller_is_admin: bool) -> Result<DomainName, Error> {
        let not_allowed =
            |message: String| Err(Error::new(ErrorCode::AddressDomainNotAllowed, message));
        match self.setting {
            CustomDomains::Off => {
                return not_allowed(
                    "This server does not take custom domains (`content.custom_domains` is \
                     \"off\"). Ask the operator."
                        .to_owned(),
                );
            }
            CustomDomains::Admin if !caller_is_admin => {
                return not_allowed(
                    "On this server only someone who holds the permission `server.domains.attach` may \
                     attach a custom domain (`content.custom_domains` is \"admin\")."
                        .to_owned(),
                );
            }
            _ => {}
        }
        let name: DomainName = text
            .parse()
            .map_err(|e: InvalidDomain| Error::new(ErrorCode::AddressInvalidDomain, e.0))?;
        let invalid = |message: String| Err(Error::new(ErrorCode::AddressInvalidDomain, message));
        if name.is_at_or_under(self.hub_host) {
            return invalid(format!(
                "`{name}` is the Hub's own host, or a name under it; a space cannot be served there"
            ));
        }
        if let Some(host) = self.content_host
            && name.is_at_or_under(host)
        {
            return invalid(format!(
                "`{name}` is the content host, where spaces are served under a path, or a \
                 name under it"
            ));
        }
        if let Some(domain) = self.content_domain
            && name.is_at_or_under(domain)
        {
            return invalid(format!(
                "`{name}` is under the content domain `{domain}`; use an alias for a name there"
            ));
        }
        // A page at a parent can set cookies that browsers send to every
        // name under it: to the Hub, or to every space.
        let parents_of = [
            ("the Hub host", Some(self.hub_host)),
            ("the content domain", self.content_domain),
            ("the content host", self.content_host),
        ];
        for (what, host) in parents_of {
            if let Some(host) = host
                && is_under(host, name.as_str())
            {
                return invalid(format!(
                    "`{name}` is a parent of {what} `{host}`; a page there could set cookies \
                     that browsers also send to `{host}`"
                ));
            }
        }
        if let CustomDomains::Suffixes(suffixes) = self.setting {
            if !suffixes.iter().any(|suffix| name.is_under(suffix)) {
                return not_allowed(format!(
                    "`{name}` is not under a suffix this server lets owners attach names under: {}",
                    suffixes.join(", ")
                ));
            }
            if self
                .reserved_labels
                .iter()
                .any(|label| label == name.first_label())
            {
                return not_allowed(format!(
                    "`{}` is a reserved first label and cannot be attached by an owner",
                    name.first_label()
                ));
            }
        }
        Ok(name)
    }
}

/// Whether a name a certificate is for covers a host name. `pattern` is
/// a name of the certificate, exact or `*.` followed by a domain; a
/// wildcard covers one label, so `*.example.com` covers `a.example.com`
/// and neither `example.com` nor `a.b.example.com`. Case does not matter.
pub fn covers(pattern: &str, name: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    match pattern.strip_prefix("*.") {
        Some(parent) => name
            .strip_suffix(parent)
            .and_then(|rest| rest.strip_suffix('.'))
            .is_some_and(|label| !label.is_empty() && !label.contains('.')),
        None => pattern == name,
    }
}

/// How a name of a certificate matches a host name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Match {
    Exact,
    Wildcard,
}

/// The best match of any of `patterns` for `name`: an exact one before a
/// wildcard.
pub fn best_match<'a>(patterns: impl IntoIterator<Item = &'a str>, name: &str) -> Option<Match> {
    patterns
        .into_iter()
        .filter(|pattern| covers(pattern, name))
        .map(|pattern| {
            if pattern.starts_with("*.") {
                Match::Wildcard
            } else {
                Match::Exact
            }
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> Result<DomainName, InvalidDomain> {
        text.parse()
    }

    #[test]
    fn a_domain_is_lower_case_ascii_with_two_labels_or_more() {
        for good in [
            "sales.example.com",
            "a.b",
            "xn--80ak6aa92e.example.com",
            "a-1.apps.example.com",
            &format!("{}.example.com", "a".repeat(63)),
        ] {
            assert_eq!(name(good).unwrap().as_str(), good);
        }
        for bad in [
            "",
            "localhost",
            "Sales.example.com",
            "*.example.com",
            "a.*.example.com",
            "sales.example.com.",
            ".example.com",
            "a..example.com",
            "-a.example.com",
            "a-.example.com",
            "a_b.example.com",
            "sales.example.com:443",
            "https://sales.example.com",
            "sales.example.com/x",
            "s\u{e4}les.example.com",
            "10.0.0.1",
            "a b.example.com",
            &format!("{}.example.com", "a".repeat(64)),
        ] {
            assert!(name(bad).is_err(), "{bad:?}");
        }
        let long = format!("{}.com", vec!["a".repeat(62); 4].join("."));
        assert!(long.len() > MAX_LEN);
        assert!(name(&long).is_err());
        assert!(
            name("Sales.example.com")
                .unwrap_err()
                .0
                .contains("lower case")
        );
        assert!(name("*.example.com").unwrap_err().0.contains("wildcard"));
        assert!(name("localhost").unwrap_err().0.contains("two labels"));
    }

    #[test]
    fn under_is_at_a_label_boundary() {
        let a = name("a.apps.example.com").unwrap();
        assert!(a.is_under("apps.example.com"));
        assert!(a.is_under("example.com"));
        assert!(!a.is_under("a.apps.example.com"));
        assert!(a.is_at_or_under("a.apps.example.com"));
        assert!(
            !name("badapps.example.com")
                .unwrap()
                .is_under("apps.example.com")
        );
        assert!(!a.is_under(""));
        assert_eq!(a.first_label(), "a");
    }

    #[test]
    fn the_setting_is_a_word_or_a_list() {
        #[derive(Deserialize, Serialize)]
        struct T {
            v: CustomDomains,
        }
        let read = |text: &str| toml::from_str::<T>(text).map(|t| t.v);
        assert_eq!(read("v = \"off\"").unwrap(), CustomDomains::Off);
        assert_eq!(read("v = \"admin\"").unwrap(), CustomDomains::Admin);
        assert_eq!(
            read("v = [\"apps.example.com\"]").unwrap(),
            CustomDomains::Suffixes(vec!["apps.example.com".into()])
        );
        assert!(read("v = \"on\"").is_err());
        assert!(read("v = 1").is_err());
        let written = toml::to_string(&T {
            v: CustomDomains::Suffixes(vec!["x.example.com".into()]),
        })
        .unwrap();
        assert_eq!(written.trim(), "v = [\"x.example.com\"]");
    }

    fn policy<'a>(setting: &'a CustomDomains, reserved: &'a [String]) -> Policy<'a> {
        Policy {
            setting,
            reserved_labels: reserved,
            hub_host: "hub.example.com",
            content_domain: Some("apps.test"),
            content_host: None,
        }
    }

    fn reserved() -> Vec<String> {
        DEFAULT_RESERVED_LABELS
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    }

    fn code(result: Result<DomainName, Error>) -> ErrorCode {
        result.unwrap_err().code
    }

    #[test]
    fn off_refuses_everyone_and_admin_refuses_owners() {
        let reserved = reserved();
        let off = CustomDomains::Off;
        for admin in [false, true] {
            assert_eq!(
                code(policy(&off, &reserved).check("a.example.org", admin)),
                ErrorCode::AddressDomainNotAllowed
            );
            // Whatever the text: the setting comes first.
            assert_eq!(
                code(policy(&off, &reserved).check("Not A Name", admin)),
                ErrorCode::AddressDomainNotAllowed
            );
        }
        let only_admin = CustomDomains::Admin;
        assert_eq!(
            code(policy(&only_admin, &reserved).check("a.example.org", false)),
            ErrorCode::AddressDomainNotAllowed
        );
        // A permission decides, so the refusal names it.
        let refused = policy(&only_admin, &reserved)
            .check("a.example.org", false)
            .unwrap_err();
        assert!(
            refused.message.contains("`server.domains.attach`"),
            "{}",
            refused.message
        );
        let p = policy(&only_admin, &reserved);
        assert_eq!(
            p.check("a.example.org", true).unwrap().as_str(),
            "a.example.org"
        );
        // An administrator is not held to the reserved labels.
        assert!(p.check("www.example.org", true).is_ok());
    }

    #[test]
    fn a_suffix_list_lets_owners_attach_below_a_suffix_but_not_a_reserved_label() {
        let reserved = reserved();
        let suffixes = CustomDomains::Suffixes(vec!["apps.example.com".into()]);
        let p = Policy {
            hub_host: "hub.example.net",
            ..policy(&suffixes, &reserved)
        };
        assert!(p.check("a.apps.example.com", false).is_ok());
        assert!(p.check("a.b.apps.example.com", false).is_ok());
        for refused in [
            "badapps.example.com",
            "a.other.com",
            "www.apps.example.com",
            "api.apps.example.com",
            "apps.example.com",
        ] {
            assert_eq!(
                code(p.check(refused, false)),
                ErrorCode::AddressDomainNotAllowed,
                "{refused}"
            );
        }
        // Not a name at all, or a name of the Hub: invalid, before the
        // suffix is looked at.
        for invalid in [
            "A.apps.example.com",
            "*.apps.example.com",
            "apps",
            "hub.example.net",
            "x.hub.example.net",
            "apps.test",
            "sales.apps.test",
        ] {
            assert_eq!(
                code(p.check(invalid, false)),
                ErrorCode::AddressInvalidDomain,
                "{invalid}"
            );
        }
        // The operator's own list replaces the default one.
        let own = vec!["shop".to_owned()];
        let p = Policy {
            reserved_labels: &own,
            ..p
        };
        assert!(p.check("www.apps.example.com", false).is_ok());
        assert_eq!(
            code(p.check("shop.apps.example.com", false)),
            ErrorCode::AddressDomainNotAllowed
        );
    }

    #[test]
    fn the_content_host_of_host_mode_cannot_be_attached() {
        let reserved = reserved();
        let admin = CustomDomains::Admin;
        let p = Policy {
            content_domain: None,
            content_host: Some("apps.example-apps.com"),
            ..policy(&admin, &reserved)
        };
        assert_eq!(
            code(p.check("apps.example-apps.com", true)),
            ErrorCode::AddressInvalidDomain
        );
        // A page below the content host could set cookies for it.
        assert_eq!(
            code(p.check("a.apps.example-apps.com", true)),
            ErrorCode::AddressInvalidDomain
        );
    }

    #[test]
    fn a_parent_of_the_hub_host_or_of_content_cannot_be_attached() {
        let admin = CustomDomains::Admin;
        let reserved = reserved();
        let subdomain = Policy {
            content_domain: Some("apps.example-apps.com"),
            ..policy(&admin, &reserved)
        };
        let host = Policy {
            content_domain: None,
            content_host: Some("content.example-apps.org"),
            ..policy(&admin, &reserved)
        };
        for (p, parent) in [
            (&subdomain, "example.com"),
            (&subdomain, "example-apps.com"),
            (&host, "example.com"),
            (&host, "example-apps.org"),
        ] {
            let refused = p.check(parent, true).unwrap_err();
            assert_eq!(refused.code, ErrorCode::AddressInvalidDomain, "{parent}");
            assert!(refused.message.contains("is a parent of"), "{parent}");
        }
        // A sibling is no parent.
        assert!(subdomain.check("other.example.com", true).is_ok());
        assert!(host.check("other.example-apps.org", true).is_ok());
    }

    #[test]
    fn a_wildcard_covers_one_label_and_an_exact_name_wins() {
        assert!(covers("*.apps.example.com", "a.apps.example.com"));
        assert!(covers("*.Apps.Example.com", "A.apps.example.com"));
        assert!(!covers("*.apps.example.com", "apps.example.com"));
        assert!(!covers("*.apps.example.com", "a.b.apps.example.com"));
        assert!(!covers("*.apps.example.com", "aapps.example.com"));
        assert!(covers("a.apps.example.com", "a.apps.example.com"));
        assert!(!covers("a.apps.example.com", "b.apps.example.com"));
        assert_eq!(
            best_match(
                ["*.apps.example.com", "a.apps.example.com"],
                "a.apps.example.com"
            ),
            Some(Match::Exact)
        );
        assert_eq!(
            best_match(["*.apps.example.com"], "a.apps.example.com"),
            Some(Match::Wildcard)
        );
        assert_eq!(best_match(["x.example.com"], "a.apps.example.com"), None);
    }
}
