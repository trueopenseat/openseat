//! The request format between the Hub and `openseat-pam`, the root
//! program that checks host-account passwords through PAM.
//!
//! It lives in this crate so that the Hub and the program use the same
//! definitions; the program may depend on nothing else of the workspace.
//! It is binary, with no `serde`, so that a review can read the whole
//! parser of the root process here. All integers are big-endian.
//!
//! ```text
//! request   = version:u8 (=1)  kind:u8
//!             kind 1 (authenticate): len:u16 user  len:u16 password  len:u16 client_addr
//!             kind 2 (version):      nothing
//! answer    = version:u8 (=1)  status:u8
//!             status 0 (accepted): uid:u32  gid:u32  len:u16 name
//!                                  count:u16  count × (gid:u32  len:u16 group_name)
//!             status 1 (refused):  nothing
//!             status 2 (version):  oldest:u8  newest:u8
//! ```
//!
//! One connection carries one request and one answer. A request of a
//! version the program does not speak is answered with status 2, which
//! names the versions it does speak; so is a `kind 2` request. An answer
//! of status 2 has the same form in every version, so a decoder reads it
//! whatever its version byte says.
//!
//! The password is never copied by this module: a decoded request
//! borrows it from the caller's buffer, and `encode_request` writes it
//! into a buffer the caller owns, so that the caller can wipe both. A
//! request's `Debug` leaves it out.

use std::fmt;
use std::net::IpAddr;

/// The version of this format.
pub const VERSION: u8 = 1;

/// The oldest version the program still answers.
pub const OLDEST_VERSION: u8 = 1;

/// Where the program's socket is.
pub const PAM_SOCKET: &str = "/run/openseat-pam/pam.sock";

/// A request's kinds.
const KIND_AUTHENTICATE: u8 = 1;
const KIND_VERSION: u8 = 2;

/// An answer's statuses.
const STATUS_ACCEPTED: u8 = 0;
const STATUS_REFUSED: u8 = 1;
const STATUS_VERSIONS: u8 = 2;

/// The limits of the format. Anything beyond them is malformed.
pub mod limits {
    use std::time::Duration;

    /// A user name, in bytes.
    pub const MAX_USER: usize = 64;
    /// A password, in bytes. An empty password is not malformed: the
    /// program refuses it as it refuses a wrong one, after the same time.
    pub const MAX_PASSWORD: usize = 512;
    /// A client address, an IPv4 or IPv6 address in text, in bytes.
    pub const MAX_CLIENT_ADDR: usize = 64;
    /// The groups of an accepted account.
    pub const MAX_GROUPS: usize = 1024;
    /// A group's name, in bytes.
    pub const MAX_GROUP_NAME: usize = 256;
    /// The longest request: the version, the kind and three fields.
    pub const MAX_REQUEST: usize = 2 + (2 + MAX_USER) + (2 + MAX_PASSWORD) + (2 + MAX_CLIENT_ADDR);
    /// The longest answer.
    pub const MAX_ANSWER: usize = 300 * 1024;
    /// How long a caller has to send its whole request.
    pub const READ_REQUEST: Duration = Duration::from_secs(5);
    /// How many connections the program's socket admits at once
    /// (`MaxConnections=` of `openseat-pam.socket`). systemd closes one
    /// beyond it rather than queueing it, so the Hub never opens more.
    pub const MAX_CONNECTIONS: usize = 16;
}

/// A request to the program.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Request<'a> {
    /// Is this the password of this account? `client_addr` is the address
    /// the Hub saw the attempt come from; the program gives it to PAM as
    /// `PAM_RHOST`.
    Authenticate {
        user: &'a str,
        password: &'a [u8],
        client_addr: &'a str,
    },
    /// Which versions does the program speak?
    Version,
}

impl fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Request::Authenticate {
                user, client_addr, ..
            } => f
                .debug_struct("Authenticate")
                .field("user", user)
                .field("password", &"<hidden>")
                .field("client_addr", client_addr)
                .finish(),
            Request::Version => f.write_str("Version"),
        }
    }
}

/// One group of an accepted account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub gid: u32,
    pub name: String,
}

/// An accepted account: its numeric id, its primary group, its name as
/// the host's account database gives it, and its groups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub uid: u32,
    pub gid: u32,
    pub name: String,
    pub groups: Vec<Group>,
}

/// The program's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Accepted(Account),
    /// No reason is ever given.
    Refused,
    /// The versions the program speaks.
    Versions {
        oldest: u8,
        newest: u8,
    },
}

/// Why bytes could not be encoded or decoded. It never holds a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// The bytes so far are the beginning of a valid message.
    Incomplete,
    /// A request of a version this side does not speak.
    OtherVersion(u8),
    /// Not a valid message, whatever follows.
    Invalid(&'static str),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolError::Incomplete => f.write_str("the message is not complete"),
            ProtocolError::OtherVersion(v) => write!(f, "a message of version {v}"),
            ProtocolError::Invalid(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Whether a name may be asked about at all: 1 to 64 bytes of ASCII
/// letters, digits, `.`, `_`, `-` and `@`, beginning with a letter, a
/// digit or `_`. The Hub refuses other names without asking the program,
/// and the program refuses them before PAM.
pub fn valid_user_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= limits::MAX_USER
        && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@'))
}

/// Whether a name is never admitted, whatever the configuration says:
/// `root`, and names beginning `openseat-`, which are the Hub's own (its
/// unit users are `openseat-u<id>`). Compared without regard to case,
/// since a directory may not regard it either.
pub fn reserved_user_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "root" || lower.starts_with("openseat-")
}

/// Whether a client address is an IPv4 or IPv6 address in text.
pub fn valid_client_addr(addr: &str) -> bool {
    !addr.is_empty() && addr.len() <= limits::MAX_CLIENT_ADDR && addr.parse::<IpAddr>().is_ok()
}

fn put_field(out: &mut Vec<u8>, bytes: &[u8]) {
    // Every caller checked the length against a limit below 2^16.
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// Writes a request into `out`, which is cleared first. The room it needs
/// is reserved before anything is written, so the password is written
/// once and never left behind by a reallocation of `out`; a caller that
/// holds `out` in a zeroing buffer wipes the only copy.
pub fn encode_request(request: &Request<'_>, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
    out.clear();
    match request {
        Request::Version => {
            out.extend_from_slice(&[VERSION, KIND_VERSION]);
        }
        Request::Authenticate {
            user,
            password,
            client_addr,
        } => {
            if user.is_empty() || user.len() > limits::MAX_USER {
                return Err(ProtocolError::Invalid("the user name is not 1 to 64 bytes"));
            }
            if password.len() > limits::MAX_PASSWORD {
                return Err(ProtocolError::Invalid(
                    "the password is longer than 512 bytes",
                ));
            }
            if !valid_client_addr(client_addr) {
                return Err(ProtocolError::Invalid(
                    "the client address is not an IP address of at most 64 bytes",
                ));
            }
            let size = 2 + 2 + user.len() + 2 + password.len() + 2 + client_addr.len();
            if out.capacity() < size {
                // A fresh allocation of the right size, before the password
                // is in it.
                *out = Vec::with_capacity(size);
            }
            out.extend_from_slice(&[VERSION, KIND_AUTHENTICATE]);
            put_field(out, user.as_bytes());
            put_field(out, password);
            put_field(out, client_addr.as_bytes());
        }
    }
    Ok(())
}

/// Reads fields from a message that may not have arrived whole.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self
            .at
            .checked_add(n)
            .ok_or(ProtocolError::Invalid("too long"))?;
        let taken = self
            .bytes
            .get(self.at..end)
            .ok_or(ProtocolError::Incomplete)?;
        self.at = end;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, ProtocolError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// A field with its length, checked against the bounds before the
    /// field itself is waited for.
    fn field(
        &mut self,
        min: usize,
        max: usize,
        why: &'static str,
    ) -> Result<&'a [u8], ProtocolError> {
        let len = usize::from(self.u16()?);
        if len < min || len > max {
            return Err(ProtocolError::Invalid(why));
        }
        self.take(len)
    }

    fn text(
        &mut self,
        min: usize,
        max: usize,
        why: &'static str,
    ) -> Result<&'a str, ProtocolError> {
        std::str::from_utf8(self.field(min, max, why)?)
            .map_err(|_| ProtocolError::Invalid("a text field is not UTF-8"))
    }

    fn finish(&self) -> Result<(), ProtocolError> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(ProtocolError::Invalid("bytes follow the message"))
        }
    }
}

/// Reads a request from the bytes received so far. `Incomplete` means
/// that more must be read; every other error means the bytes can never
/// become a valid request. A bad length is found as soon as the length
/// has arrived, before its field is waited for.
pub fn decode_request(bytes: &[u8]) -> Result<Request<'_>, ProtocolError> {
    let mut r = Reader { bytes, at: 0 };
    let version = r.u8()?;
    if version != VERSION {
        return Err(ProtocolError::OtherVersion(version));
    }
    let request = match r.u8()? {
        KIND_VERSION => Request::Version,
        KIND_AUTHENTICATE => {
            let user = r.text(1, limits::MAX_USER, "the user name is not 1 to 64 bytes")?;
            let password = r.field(
                0,
                limits::MAX_PASSWORD,
                "the password is longer than 512 bytes",
            )?;
            let client_addr = r.text(
                1,
                limits::MAX_CLIENT_ADDR,
                "the client address is not 1 to 64 bytes",
            )?;
            if !valid_client_addr(client_addr) {
                return Err(ProtocolError::Invalid(
                    "the client address is not an IP address",
                ));
            }
            Request::Authenticate {
                user,
                password,
                client_addr,
            }
        }
        _ => return Err(ProtocolError::Invalid("an unknown kind of request")),
    };
    r.finish()?;
    Ok(request)
}

/// Whether a group name may be sent: 1 to 256 bytes, without control
/// characters, which a log or a page could show as something else.
pub fn valid_group_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= limits::MAX_GROUP_NAME && !name.chars().any(char::is_control)
}

fn check_account(account: &Account) -> Result<(), ProtocolError> {
    if !valid_user_name(&account.name) {
        return Err(ProtocolError::Invalid(
            "the account's name breaks the rule of user names",
        ));
    }
    if account.groups.len() > limits::MAX_GROUPS {
        return Err(ProtocolError::Invalid("more than 1024 groups"));
    }
    if !account.groups.iter().all(|g| valid_group_name(&g.name)) {
        return Err(ProtocolError::Invalid(
            "a group name is not 1 to 256 bytes without control characters",
        ));
    }
    Ok(())
}

/// Writes an answer. An accepted account that breaks a limit is an error,
/// never a shortened answer.
pub fn encode_answer(answer: &Answer) -> Result<Vec<u8>, ProtocolError> {
    let mut out = vec![VERSION];
    match answer {
        Answer::Refused => out.push(STATUS_REFUSED),
        Answer::Versions { oldest, newest } => {
            out.extend_from_slice(&[STATUS_VERSIONS, *oldest, *newest]);
        }
        Answer::Accepted(account) => {
            check_account(account)?;
            out.push(STATUS_ACCEPTED);
            out.extend_from_slice(&account.uid.to_be_bytes());
            out.extend_from_slice(&account.gid.to_be_bytes());
            put_field(&mut out, account.name.as_bytes());
            out.extend_from_slice(&(account.groups.len() as u16).to_be_bytes());
            for group in &account.groups {
                out.extend_from_slice(&group.gid.to_be_bytes());
                put_field(&mut out, group.name.as_bytes());
            }
        }
    }
    if out.len() > limits::MAX_ANSWER {
        return Err(ProtocolError::Invalid("the answer is longer than 300 KiB"));
    }
    Ok(out)
}

/// Reads an answer from the bytes received so far.
pub fn decode_answer(bytes: &[u8]) -> Result<Answer, ProtocolError> {
    if bytes.len() > limits::MAX_ANSWER {
        return Err(ProtocolError::Invalid("the answer is longer than 300 KiB"));
    }
    let mut r = Reader { bytes, at: 0 };
    let version = r.u8()?;
    let status = r.u8()?;
    // Status 2 has the same form in every version: it is how a program
    // of another version says which it speaks.
    if status == STATUS_VERSIONS {
        let (oldest, newest) = (r.u8()?, r.u8()?);
        r.finish()?;
        if oldest == 0 || oldest > newest {
            return Err(ProtocolError::Invalid("the versions are not a range"));
        }
        return Ok(Answer::Versions { oldest, newest });
    }
    if version != VERSION {
        return Err(ProtocolError::OtherVersion(version));
    }
    let answer = match status {
        STATUS_REFUSED => Answer::Refused,
        STATUS_ACCEPTED => {
            let uid = r.u32()?;
            let gid = r.u32()?;
            let name = r
                .text(
                    1,
                    limits::MAX_USER,
                    "the account's name is not 1 to 64 bytes",
                )?
                .to_owned();
            let count = usize::from(r.u16()?);
            if count > limits::MAX_GROUPS {
                return Err(ProtocolError::Invalid("more than 1024 groups"));
            }
            let mut groups = Vec::with_capacity(count);
            for _ in 0..count {
                let gid = r.u32()?;
                let name = r
                    .text(
                        1,
                        limits::MAX_GROUP_NAME,
                        "a group name is not 1 to 256 bytes",
                    )?
                    .to_owned();
                groups.push(Group { gid, name });
            }
            let account = Account {
                uid,
                gid,
                name,
                groups,
            };
            check_account(&account)?;
            Answer::Accepted(account)
        }
        _ => return Err(ProtocolError::Invalid("an unknown status")),
    };
    r.finish()?;
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(request: &Request<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        encode_request(request, &mut out).unwrap();
        out
    }

    fn account(groups: usize) -> Account {
        Account {
            uid: 1001,
            gid: 1001,
            name: "alice".to_owned(),
            groups: (0..groups)
                .map(|i| Group {
                    gid: 2000 + i as u32,
                    name: format!("g{i}"),
                })
                .collect(),
        }
    }

    #[test]
    fn a_request_round_trips_and_has_the_documented_bytes() {
        let request = Request::Authenticate {
            user: "alice",
            password: b"pw",
            client_addr: "192.0.2.1",
        };
        let bytes = encoded(&request);
        assert_eq!(
            bytes,
            [
                &[1u8, 1, 0, 5][..],
                b"alice",
                &[0, 2],
                b"pw",
                &[0, 9],
                b"192.0.2.1"
            ]
            .concat()
        );
        assert_eq!(decode_request(&bytes), Ok(request));
        assert_eq!(encoded(&Request::Version), [1, 2]);
        assert_eq!(decode_request(&[1, 2]), Ok(Request::Version));
    }

    #[test]
    fn every_prefix_of_a_request_is_incomplete_and_a_longer_one_is_invalid() {
        let bytes = encoded(&Request::Authenticate {
            user: "alice",
            password: b"correct horse",
            client_addr: "2001:db8::1",
        });
        for n in 0..bytes.len() {
            assert_eq!(
                decode_request(&bytes[..n]),
                Err(ProtocolError::Incomplete),
                "{n}"
            );
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(matches!(
            decode_request(&longer),
            Err(ProtocolError::Invalid(_))
        ));
        assert!(matches!(
            decode_request(&[1, 2, 0]),
            Err(ProtocolError::Invalid(_))
        ));
    }

    #[test]
    fn another_version_is_known_from_the_first_byte() {
        assert_eq!(decode_request(&[2]), Err(ProtocolError::OtherVersion(2)));
        assert_eq!(decode_request(&[0, 1]), Err(ProtocolError::OtherVersion(0)));
        assert!(matches!(
            decode_request(&[1, 3]),
            Err(ProtocolError::Invalid(_))
        ));
    }

    #[test]
    fn every_limit_of_a_request_is_refused_when_its_length_arrives() {
        // The user name: 0 and 65 bytes, refused before the bytes come.
        assert!(matches!(
            decode_request(&[1, 1, 0, 0]),
            Err(ProtocolError::Invalid(_))
        ));
        assert!(matches!(
            decode_request(&[1, 1, 0, 65]),
            Err(ProtocolError::Invalid(_))
        ));
        // The password: 513 bytes.
        let mut long_password = vec![1, 1, 0, 1, b'a'];
        long_password.extend_from_slice(&513u16.to_be_bytes());
        assert!(matches!(
            decode_request(&long_password),
            Err(ProtocolError::Invalid(_))
        ));
        // The client address: 0 and 65 bytes, and text that is no address.
        for len in [0u16, 65] {
            let mut bytes = vec![1, 1, 0, 1, b'a', 0, 1, b'p'];
            bytes.extend_from_slice(&len.to_be_bytes());
            assert!(matches!(
                decode_request(&bytes),
                Err(ProtocolError::Invalid(_))
            ));
        }
        let mut bytes = vec![1, 1, 0, 1, b'a', 0, 1, b'p', 0, 4];
        bytes.extend_from_slice(b"host");
        assert!(matches!(
            decode_request(&bytes),
            Err(ProtocolError::Invalid(_))
        ));
        // A user name that is not UTF-8.
        assert!(matches!(
            decode_request(&[1, 1, 0, 1, 0xff, 0, 0, 0, 3, b'1', b':', b':']),
            Err(ProtocolError::Invalid(_))
        ));
        // The longest request is accepted, and is MAX_REQUEST bytes.
        let user = "u".repeat(64);
        let password = vec![b'p'; 512];
        let addr = "0000:0000:0000:0000:0000:ffff:198.51.100.255";
        let bytes = encoded(&Request::Authenticate {
            user: &user,
            password: &password,
            client_addr: addr,
        });
        assert!(decode_request(&bytes).is_ok());
        assert!(bytes.len() <= limits::MAX_REQUEST);
        // An empty password is a valid request: the program refuses it.
        assert!(
            decode_request(&encoded(&Request::Authenticate {
                user: "a",
                password: b"",
                client_addr: "::1",
            }))
            .is_ok()
        );
    }

    #[test]
    fn encoding_refuses_what_decoding_would() {
        let mut out = Vec::new();
        for (user, password, addr) in [
            ("", &b"p"[..], "::1"),
            (&*"u".repeat(65), b"p", "::1"),
            ("u", &[b'p'; 513], "::1"),
            ("u", b"p", "localhost"),
            ("u", b"p", ""),
        ] {
            assert!(
                encode_request(
                    &Request::Authenticate {
                        user,
                        password,
                        client_addr: addr,
                    },
                    &mut out,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn encoding_a_request_writes_the_password_once_into_a_buffer_of_the_right_size() {
        let mut out = Vec::new();
        let request = Request::Authenticate {
            user: "alice",
            password: b"secret",
            client_addr: "::1",
        };
        encode_request(&request, &mut out).unwrap();
        assert_eq!(out.capacity(), out.len());
        // A buffer with room is reused, not replaced.
        let mut roomy = Vec::with_capacity(limits::MAX_REQUEST);
        let before = roomy.as_ptr();
        encode_request(&request, &mut roomy).unwrap();
        assert_eq!(roomy.as_ptr(), before);
    }

    #[test]
    fn a_requests_debug_leaves_out_the_password() {
        let request = Request::Authenticate {
            user: "alice",
            password: b"hunter2-secret",
            client_addr: "::1",
        };
        let text = format!("{request:?}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("alice"), "{text}");
    }

    #[test]
    fn answers_round_trip() {
        for answer in [
            Answer::Refused,
            Answer::Versions {
                oldest: 1,
                newest: 1,
            },
            Answer::Accepted(account(0)),
            Answer::Accepted(account(3)),
        ] {
            let bytes = encode_answer(&answer).unwrap();
            assert_eq!(decode_answer(&bytes), Ok(answer.clone()));
            for n in 0..bytes.len() {
                assert_eq!(decode_answer(&bytes[..n]), Err(ProtocolError::Incomplete));
            }
            let mut longer = bytes.clone();
            longer.push(0);
            assert!(matches!(
                decode_answer(&longer),
                Err(ProtocolError::Invalid(_))
            ));
        }
        assert_eq!(encode_answer(&Answer::Refused).unwrap(), [1, 1]);
        assert_eq!(
            encode_answer(&Answer::Versions {
                oldest: 1,
                newest: 1
            })
            .unwrap(),
            [1, 2, 1, 1]
        );
    }

    #[test]
    fn a_version_answer_is_read_whatever_its_version_byte() {
        assert_eq!(
            decode_answer(&[7, 2, 3, 7]),
            Ok(Answer::Versions {
                oldest: 3,
                newest: 7
            })
        );
        assert!(matches!(
            decode_answer(&[1, 2, 2, 1]),
            Err(ProtocolError::Invalid(_))
        ));
        assert!(matches!(
            decode_answer(&[1, 2, 0, 1]),
            Err(ProtocolError::Invalid(_))
        ));
        assert_eq!(decode_answer(&[2, 1]), Err(ProtocolError::OtherVersion(2)));
        assert!(matches!(
            decode_answer(&[1, 9]),
            Err(ProtocolError::Invalid(_))
        ));
    }

    #[test]
    fn every_limit_of_an_answer_is_refused() {
        // 1024 groups with names of 256 bytes fit in 300 KiB.
        let mut big = account(0);
        big.groups = (0..1024)
            .map(|i| Group {
                gid: i,
                name: "g".repeat(256),
            })
            .collect();
        let bytes = encode_answer(&Answer::Accepted(big.clone())).unwrap();
        assert!(bytes.len() <= limits::MAX_ANSWER);
        assert_eq!(decode_answer(&bytes), Ok(Answer::Accepted(big.clone())));
        // 1025 groups.
        let mut more = big.clone();
        more.groups.push(Group {
            gid: 1,
            name: "x".to_owned(),
        });
        assert!(encode_answer(&Answer::Accepted(more)).is_err());
        let mut bytes = encode_answer(&Answer::Accepted(account(0))).unwrap();
        let count_at = bytes.len() - 2;
        bytes[count_at..].copy_from_slice(&1025u16.to_be_bytes());
        assert!(matches!(
            decode_answer(&bytes),
            Err(ProtocolError::Invalid(_))
        ));
        // A group name of 0 and of 257 bytes, and names with control
        // characters.
        for name in [
            String::new(),
            "g".repeat(257),
            "a\nb".to_owned(),
            "a\u{1b}[31m".to_owned(),
            "\u{85}".to_owned(),
        ] {
            assert!(!valid_group_name(&name), "{name:?}");
            let mut bad = account(0);
            bad.groups.push(Group { gid: 1, name });
            assert!(encode_answer(&Answer::Accepted(bad)).is_err());
        }
        assert!(valid_group_name("domain users@corp.example"));
        // Decoding refuses them too.
        let mut good = account(0);
        good.groups.push(Group {
            gid: 1,
            name: "a_b".to_owned(),
        });
        let mut bytes = encode_answer(&Answer::Accepted(good)).unwrap();
        let at = bytes.len() - 2;
        bytes[at] = b'\n';
        assert!(matches!(
            decode_answer(&bytes),
            Err(ProtocolError::Invalid(_))
        ));
        // An account name that breaks the rule.
        for name in ["", "-x", "a b", &"a".repeat(65)] {
            let mut bad = account(0);
            bad.name = name.to_owned();
            assert!(encode_answer(&Answer::Accepted(bad)).is_err(), "{name}");
        }
        // More than 300 KiB.
        assert!(matches!(
            decode_answer(&vec![1; limits::MAX_ANSWER + 1]),
            Err(ProtocolError::Invalid(_))
        ));
    }

    #[test]
    fn the_name_rule() {
        for good in ["alice", "a", "_svc", "a.b-c_d@corp.example", "9lives"] {
            assert!(valid_user_name(good), "{good}");
        }
        for bad in [
            "",
            "-a",
            ".a",
            "@a",
            "a b",
            "a/b",
            "a:b",
            "é",
            "a\0",
            &"a".repeat(65),
        ] {
            assert!(!valid_user_name(bad), "{bad:?}");
        }
        assert!(valid_user_name(&"a".repeat(64)));
        for reserved in ["root", "ROOT", "openseat-u61184", "OpenSeat-x"] {
            assert!(reserved_user_name(reserved), "{reserved}");
        }
        for free in ["openseat", "rooted", "alice"] {
            assert!(!reserved_user_name(free), "{free}");
        }
    }
}
