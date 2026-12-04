//! Mail about the result of a run (stage 3a, §2): the address rule, the
//! entries of a space's two lists, and what a mail is made from.
//!
//! An address here is always a single plain address: a local part of
//! letters, digits and `._+-`, an `@` and a domain. No display name,
//! quotes, comments, address literals or line breaks, so that nothing a
//! space's owner types can reach a header or an SMTP command as anything
//! but one address. Nor `%` or `!`, with which some servers relay a mail
//! on to another address (`a%b@relay`, `b!a@relay`).

use crate::error::{Error, ErrorCode, Result};
use crate::id::{RunId, UserId};
use std::fmt;

/// The most addresses one list may hold.
pub const MAX_ADDRESSES: usize = 20;

/// The longest title a mail shows, in characters.
pub const TITLE_CHARS: usize = 200;

/// One plain address. The domain is kept in lower case; the local part
/// as it was given.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Address(String);

fn invalid(text: &str, why: &str) -> Error {
    // The text is shown cut and with control characters made visible: it
    // may be anything a caller sent.
    let shown: String = text
        .chars()
        .take(80)
        .flat_map(char::escape_default)
        .collect();
    Error::new(
        ErrorCode::MailInvalid,
        format!(
            "`{shown}` is not a plain mail address: {why}. Write it as `name@example.com`, \
             without a display name, quotes or spaces"
        ),
    )
}

fn local_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')
}

/// Whether `domain` is a domain name: labels of letters, digits and
/// hyphens, separated by dots, none starting or ending with a hyphen.
fn is_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain.len() <= 253
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl Address {
    /// Parses one address by the rule of §2.
    ///
    /// Errors: `mail.invalid`.
    pub fn parse(text: &str) -> Result<Address> {
        if text.len() > 254 {
            return Err(invalid(text, "it is longer than 254 characters"));
        }
        let Some((local, domain)) = text.split_once('@') else {
            return Err(invalid(text, "it has no `@`"));
        };
        if domain.contains('@') {
            return Err(invalid(text, "it has more than one `@`"));
        }
        if local.is_empty() || local.len() > 64 || !local.bytes().all(local_char) {
            return Err(invalid(
                text,
                "the part before `@` must be 1 to 64 letters, digits and `._+-`",
            ));
        }
        if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
            return Err(invalid(
                text,
                "the part before `@` may not begin or end with a dot or hold two in a row",
            ));
        }
        if !is_domain(domain) {
            return Err(invalid(
                text,
                "the part after `@` must be a domain name of letters, digits, hyphens and dots",
            ));
        }
        Ok(Address(format!("{local}@{}", domain.to_ascii_lowercase())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The domain, in lower case.
    pub fn domain(&self) -> &str {
        self.0.rsplit_once('@').map_or("", |(_, domain)| domain)
    }

    /// The part before `@`.
    pub fn local(&self) -> &str {
        self.0.rsplit_once('@').map_or("", |(local, _)| local)
    }

    /// The whole address in lower case, by which two addresses are the same
    /// person's.
    pub fn key(&self) -> String {
        self.0.to_ascii_lowercase()
    }

    /// Whether `text`, an address as an account stores it, is this one:
    /// the same once letters are put in lower case, in the local part as
    /// in the domain. Only ASCII letters are folded; any other character
    /// must be equal.
    pub fn same_as(&self, text: &str) -> bool {
        text.eq_ignore_ascii_case(&self.0)
    }

    /// Whether the domain is one of `allowed`, compared in lower case and
    /// exactly: a subdomain of an allowed domain is not allowed.
    pub fn in_domains(&self, allowed: &[String]) -> bool {
        allowed
            .iter()
            .any(|d| d.to_ascii_lowercase() == self.domain())
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Address({})", self.0)
    }
}

/// Whether `domain` may stand in `email.allowed_domains`: a domain name in
/// lower case.
pub fn is_allowed_domain(domain: &str) -> bool {
    is_domain(domain) && !domain.bytes().any(|b| b.is_ascii_uppercase())
}

/// The sender of `email.from`: an address, or a display name and an
/// address in angle brackets. The name is plain text on one line, without
/// quotes, angle brackets or backslashes, at most 100 characters.
///
/// Errors: `mail.invalid`.
pub fn parse_sender(text: &str) -> Result<(Option<String>, Address)> {
    let text = text.trim();
    let Some(open) = text.find('<') else {
        return Ok((None, Address::parse(text)?));
    };
    let Some(inner) = text[open + 1..].strip_suffix('>') else {
        return Err(invalid(text, "the address must end with `>`"));
    };
    let name = text[..open].trim();
    let bad_name = name.chars().count() > 100
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '<' | '>' | '\\'));
    if bad_name {
        return Err(invalid(
            text,
            "the name must be at most 100 characters on one line, without `\"`, `<`, `>` or `\\`",
        ));
    }
    let address = Address::parse(inner)?;
    Ok(((!name.is_empty()).then(|| name.to_owned()), address))
}

/// A group of people a list may name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MailRole {
    /// The space's owner.
    Owner,
    /// Users with the role `collaborator` on the space, directly or
    /// through a group.
    Collaborators,
    /// Users named in the space's access rules as viewers, directly or
    /// through a group.
    Viewers,
}

impl MailRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            MailRole::Owner => "owner",
            MailRole::Collaborators => "collaborators",
            MailRole::Viewers => "viewers",
        }
    }
}

/// One entry of a list: a role or an address.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Entry {
    Role(MailRole),
    Address(Address),
}

impl Entry {
    /// `owner`, `collaborators`, `viewers` or an address.
    ///
    /// Errors: `mail.invalid`.
    pub fn parse(text: &str) -> Result<Entry> {
        Ok(match text {
            "owner" => Entry::Role(MailRole::Owner),
            "collaborators" => Entry::Role(MailRole::Collaborators),
            "viewers" => Entry::Role(MailRole::Viewers),
            _ => Entry::Address(Address::parse(text)?),
        })
    }

    /// The order in which recipients are served when a limit is near:
    /// owner, collaborators, addresses, viewers.
    pub const fn rank(&self) -> u8 {
        match self {
            Entry::Role(MailRole::Owner) => 0,
            Entry::Role(MailRole::Collaborators) => 1,
            Entry::Address(_) => 2,
            Entry::Role(MailRole::Viewers) => 3,
        }
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Entry::Role(role) => f.write_str(role.as_str()),
            Entry::Address(address) => address.fmt(f),
        }
    }
}

/// Checks one list as given by a space's owner: every entry valid, its
/// address in an allowed domain, at most [`MAX_ADDRESSES`] addresses. A
/// repeated entry is kept once. Returns the entries as they are stored.
///
/// Errors: `mail.invalid`, `mail.recipient_not_allowed`.
pub fn check_list(which: &str, list: &[String], allowed: &[String]) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    for text in list {
        let entry = Entry::parse(text)?;
        if let Entry::Address(address) = &entry
            && !address.in_domains(allowed)
        {
            return Err(Error::new(
                ErrorCode::MailRecipientNotAllowed,
                format!(
                    "`{address}` is not in a domain this Hub may send mail to; the operator \
                     allows {}",
                    if allowed.is_empty() {
                        "no domain (`email.allowed_domains` is empty)".to_owned()
                    } else {
                        allowed.join(", ")
                    }
                ),
            ));
        }
        let same = |e: &Entry| match (e, &entry) {
            (Entry::Address(a), Entry::Address(b)) => a.key() == b.key(),
            (a, b) => a == b,
        };
        if !entries.iter().any(same) {
            entries.push(entry);
        }
    }
    let addresses = entries
        .iter()
        .filter(|e| matches!(e, Entry::Address(_)))
        .count();
    if addresses > MAX_ADDRESSES {
        return Err(Error::new(
            ErrorCode::MailInvalid,
            format!("`{which}` names {addresses} addresses; at most {MAX_ADDRESSES} are allowed"),
        ));
    }
    Ok(entries)
}

/// What a run ended as, as a mail tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailResult {
    Succeeded,
    Failed,
    TimedOut,
    Lost,
}

impl MailResult {
    pub const fn as_str(self) -> &'static str {
        match self {
            MailResult::Succeeded => "succeeded",
            MailResult::Failed => "failed",
            MailResult::TimedOut => "timed out",
            MailResult::Lost => "lost",
        }
    }
}

/// Why a recipient gets a mail, for its last lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MailReason {
    Role(MailRole),
    /// The owner listed the address.
    Listed,
}

/// Everything one mail about a run is made from. Every text but `title`
/// is the Hub's own; `title` is the publisher's and is cleaned by the one
/// who writes the mail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailFacts {
    /// `server.hub_host`.
    pub hub_host: String,
    pub space: String,
    /// The variant the run rendered (stage 3d); `None` for the default.
    /// Its name only, never its values (C16).
    pub variant: Option<String>,
    pub title: Option<String>,
    pub version: i64,
    pub run: RunId,
    /// Milliseconds since the epoch.
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub result: MailResult,
    /// The code of a failure.
    pub reason: Option<String>,
    /// The space's generated address, never an alias or a custom domain;
    /// for a variant, the variant's address under it.
    pub url: String,
    pub to: Address,
    pub why: MailReason,
}

/// Everything the mail to a source owner about a commit that following
/// will not try again is made from (stage 3a, C15). Every text but
/// `title` is the Hub's own; the repository, ref and commit passed the
/// rules of a source when they were stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowMailFacts {
    pub hub_host: String,
    pub space: String,
    pub title: Option<String>,
    pub repository: String,
    pub git_ref: String,
    pub commit: String,
    /// The code of the failure.
    pub reason: String,
    /// The deployment that failed, if one was made.
    pub deployment: Option<crate::id::DeploymentId>,
    pub to: Address,
}

/// One mail as it goes to the server: one recipient, a subject and a
/// plain-text body. The headers are written by the sender.
#[derive(Clone, PartialEq, Eq)]
pub struct MailMessage {
    pub to: Address,
    pub subject: String,
    pub body: String,
}

impl fmt::Debug for MailMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailMessage")
            .field("subject", &self.subject)
            .finish_non_exhaustive()
    }
}

/// Why a mail was not sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendError {
    /// The server refused this mail for good: a 5xx reply to MAIL FROM,
    /// RCPT TO or the end of the data. It is not tried again.
    pub for_good: bool,
    /// The failure is not of this mail but of the server or the
    /// configuration: it could not be reached, refused the connection,
    /// the greeting, TLS or the sign-in, or did not answer in time. Every
    /// other mail would fail the same way now.
    pub server: bool,
    /// What happened, for an operator. Holds no password.
    pub message: String,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// One person a role names, as the mail goes to them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient {
    pub user: UserId,
    pub address: Address,
}

/// Takes a title as the publisher wrote it and makes the one line a mail
/// shows: line breaks and other control characters removed, cut to
/// [`TITLE_CHARS`] characters.
pub fn clean_title(title: &str) -> String {
    // Besides the control characters: the line and paragraph separators,
    // and the marks that reorder text, which could make the line read as
    // something else.
    let unwanted = |c: char| {
        c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200e}' | '\u{200f}')
            || ('\u{202a}'..='\u{202e}').contains(&c)
            || ('\u{2066}'..='\u{2069}').contains(&c)
    };
    let one_line: String = title
        .chars()
        .map(|c| if unwanted(c) { ' ' } else { c })
        .collect();
    let squeezed = one_line.split_whitespace().collect::<Vec<_>>().join(" ");
    squeezed.chars().take(TITLE_CHARS).collect()
}

#[cfg(test)]
mod tests;
