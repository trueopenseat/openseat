//! The HTTP API: request, query and response types, and the method and path
//! of every route. The server and the CLI both use these, so they cannot
//! disagree.
//!
//! Requests refuse unknown fields. Responses do not, so that an older CLI
//! can read the answer of a newer server.

pub mod access;
pub mod addresses;
pub mod admin;
pub mod auth;
pub mod backends;
pub mod bundles;
pub mod caches;
pub mod changes;
pub mod content_types;
pub mod deployments;
pub mod device;
pub mod foreign_bundles;
pub mod galaxies;
pub mod groups;
pub mod hooks;
pub mod hub_socket;
pub mod identities;
pub mod images;
pub mod instances;
pub mod integrations;
pub mod interpreters;
pub mod logs;
pub mod mail;
pub mod meta;
pub mod nodes;
pub mod params;
pub mod rebuilds;
pub mod reviews;
pub mod roles;
pub mod runs;
pub mod schedules;
pub mod secrets;
pub mod sources;
pub mod spaces;
pub mod tokens;
pub mod users;
pub mod variants;
pub mod versions;

use crate::error::{Error, ErrorCode, Fault};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// Every path of the API begins with this, on the Hub host.
pub const API_PREFIX: &str = "/api/v1";

/// The name this API version has in `GET /meta`.
pub const API_VERSION: &str = "v1";

/// The header that carries the expected revision of a mutable resource.
pub const IF_MATCH: &str = "If-Match";

/// The header that carries a token: `Authorization: Bearer <token>`.
pub const AUTHORIZATION: &str = "Authorization";

/// The content type of an event stream.
pub const EVENT_STREAM: &str = "text/event-stream";

/// The content type of an uploaded bundle, a `tar.gz` archive.
pub const BUNDLE_CONTENT_TYPE: &str = "application/gzip";

/// An HTTP method the API uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One route: its method and its path template. A template names its
/// variable segments in braces, for example `/api/v1/spaces/{name}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub method: Method,
    /// The full template, beginning with [`API_PREFIX`].
    pub path: &'static str,
    /// Whether the request carries `If-Match: <revision>`.
    pub if_match: bool,
}

impl Route {
    pub const fn new(method: Method, path: &'static str) -> Self {
        Self {
            method,
            path,
            if_match: false,
        }
    }

    /// The same route, marked as a compare-and-set update.
    pub const fn with_if_match(mut self) -> Self {
        self.if_match = true;
        self
    }

    /// The template without [`API_PREFIX`], for a router mounted there.
    pub fn relative(&self) -> &'static str {
        self.path.strip_prefix(API_PREFIX).unwrap_or(self.path)
    }

    /// The concrete path: each variable segment replaced, in order, by the
    /// percent-encoded argument. Returns `None` when the number of
    /// arguments is not the number of variables, or an argument is empty.
    pub fn fill(&self, args: &[&str]) -> Option<String> {
        fill(self.path, args)
    }
}

/// Fills a path template; see [`Route::fill`].
pub fn fill(template: &str, args: &[&str]) -> Option<String> {
    let mut out = String::with_capacity(template.len() + 16);
    let mut args = args.iter();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let close = open + rest[open..].find('}')?;
        let arg = args.next()?;
        if arg.is_empty() {
            return None;
        }
        out.push_str(&rest[..open]);
        encode_into(&mut out, arg);
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    args.next().is_none().then_some(out)
}

fn encode_into(out: &mut String, text: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in text.bytes() {
        // Only the unreserved characters of RFC 3986 pass unchanged, so a
        // `/`, `?` or `%` in a name can never change which route is hit.
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
}

/// One path segment or query value, percent-encoded.
pub fn encode_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    encode_into(&mut out, text);
    out
}

// The typed path builders pass arguments that are never empty and match the
// template, so the fallback is never used; it keeps them free of panics.
pub(crate) fn path(route: &Route, args: &[&str]) -> String {
    route.fill(args).unwrap_or_else(|| route.path.to_owned())
}

/// Builds a query string from the fields that are set.
#[derive(Clone, Debug, Default)]
pub struct QueryBuilder {
    text: String,
}

impl QueryBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `key=value` when the value is set.
    #[must_use]
    pub fn opt<T: fmt::Display>(mut self, key: &str, value: Option<&T>) -> Self {
        if let Some(value) = value {
            self.text.push(if self.text.is_empty() { '?' } else { '&' });
            self.text.push_str(key);
            self.text.push('=');
            encode_into(&mut self.text, &value.to_string());
        }
        self
    }

    /// The query with its leading `?`, or the empty text when nothing was
    /// set.
    pub fn finish(self) -> String {
        self.text
    }
}

/// Page size when a list request names none.
pub const DEFAULT_LIMIT: u32 = 50;

/// The largest page a list request may ask for.
pub const MAX_LIMIT: u32 = 200;

/// The page size to use for a requested `limit`: the default when absent,
/// and never outside 1 to [`MAX_LIMIT`].
pub fn page_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// The query of a list that has no filters: `?limit=` and `?after=<id>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The `next` of the page before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

impl PageQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("limit", self.limit.as_ref())
            .opt("after", self.after.as_ref())
            .finish()
    }
}

/// One page of a list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// What to pass as `?after=` for the next page; `null` on the last.
    pub next: Option<String>,
}

impl<T> Page<T> {
    /// A list that fits in one page.
    pub fn last(items: Vec<T>) -> Self {
        Self { items, next: None }
    }
}

/// The value of `If-Match` for a revision.
pub fn if_match_value(revision: i64) -> String {
    revision.to_string()
}

/// Reads an `If-Match` value. The revision is sent bare; the quoted form of
/// an entity tag, `"12"`, is read as well, because some clients add the
/// quotes. Anything else, `*` included, is `None`.
pub fn parse_if_match(value: &str) -> Option<i64> {
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// A point in time. Sent as an RFC 3339 text in UTC with milliseconds;
/// stored, as in the database, as milliseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

/// A text that is not an RFC 3339 time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidTimestamp(pub String);

impl fmt::Display for InvalidTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not a time; write it like 2026-01-31T12:00:00Z",
            self.0
        )
    }
}

impl std::error::Error for InvalidTimestamp {}

impl Timestamp {
    pub const fn from_millis(millis: i64) -> Self {
        Self(millis)
    }

    pub const fn as_millis(self) -> i64 {
        self.0
    }
}

// Days since the epoch for a date of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

const DAY_MS: i64 = 86_400_000;

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, mo, d) = civil_from_days(self.0.div_euclid(DAY_MS));
        let ms = self.0.rem_euclid(DAY_MS);
        write!(
            f,
            "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
            ms / 3_600_000,
            ms / 60_000 % 60,
            ms / 1000 % 60,
            ms % 1000
        )
    }
}

impl FromStr for Timestamp {
    type Err = InvalidTimestamp;

    fn from_str(s: &str) -> Result<Self, InvalidTimestamp> {
        parse_timestamp(s).ok_or_else(|| InvalidTimestamp(s.to_owned()))
    }
}

fn digits(text: &[u8]) -> Option<i64> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

fn parse_timestamp(s: &str) -> Option<Timestamp> {
    let b = s.as_bytes();
    // The shortest form is 2026-01-31T12:00:00Z.
    if b.len() < 20 || b.len() > 40 {
        return None;
    }
    let sep = |i: usize, c: u8| b[i] == c;
    if !(sep(4, b'-') && sep(7, b'-') && sep(13, b':') && sep(16, b':')) {
        return None;
    }
    if !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let year = digits(&b[0..4])?;
    let month = digits(&b[5..7])?;
    let day = digits(&b[8..10])?;
    let hour = digits(&b[11..13])?;
    let minute = digits(&b[14..16])?;
    let second = digits(&b[17..19])?;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut at = 19;
    let mut millis = 0;
    if b[at] == b'.' {
        let start = at + 1;
        at = start;
        while at < b.len() && b[at].is_ascii_digit() {
            at += 1;
        }
        if at == start {
            return None;
        }
        // Finer than a millisecond is cut off.
        let mut scale = 100;
        for digit in &b[start..at.min(start + 3)] {
            millis += i64::from(digit - b'0') * scale;
            scale /= 10;
        }
    }
    let zone = &b[at..];
    let offset_minutes = match zone {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let h = digits(&[*h1, *h2])?;
            let m = digits(&[*m1, *m2])?;
            if h > 23 || m > 59 {
                return None;
            }
            (h * 60 + m) * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    Some(Timestamp(
        days * DAY_MS + hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
            - offset_minutes * 60_000,
    ))
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// For a field of a partial update that can also be cleared: absent leaves
/// it alone (`None`), `null` clears it (`Some(None)`), a value sets it.
pub(crate) mod clearable {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(d).map(Some)
    }
}

/// A server role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerRole {
    /// May open spaces granted to them.
    Viewer,
    /// May also create spaces.
    Publisher,
    /// May do everything.
    Admin,
    /// A role this program does not know: a newer Hub's. Never sent: a body
    /// that names it is refused with `role.not_found`.
    #[serde(other)]
    Unknown,
}

/// A role on one space. Each role may do what the roles before it may.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceRole {
    /// May open the space.
    Viewer,
    /// May deploy, roll back, change settings and secrets, read logs.
    Collaborator,
    /// May also change access rules and delete the space.
    Owner,
    /// A role this program does not know: a newer Hub's. Never sent: a body
    /// that names it is refused with `role.not_found`.
    #[serde(other)]
    Unknown,
}

// `serde(other)` must sit on the last variant, so `Unknown` is declared last
// and ordered by hand: it is the least.
impl PartialOrd for ServerRole {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ServerRole {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let rank = |r: &ServerRole| match r {
            ServerRole::Unknown => 0,
            ServerRole::Viewer => 1,
            ServerRole::Publisher => 2,
            ServerRole::Admin => 3,
        };
        rank(self).cmp(&rank(other))
    }
}

impl PartialOrd for SpaceRole {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SpaceRole {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let rank = |r: &SpaceRole| match r {
            SpaceRole::Unknown => 0,
            SpaceRole::Viewer => 1,
            SpaceRole::Collaborator => 2,
            SpaceRole::Owner => 3,
        };
        rank(self).cmp(&rank(other))
    }
}

impl ServerRole {
    /// True for a role this program does not know.
    pub const fn is_unknown(self) -> bool {
        matches!(self, ServerRole::Unknown)
    }
}

impl SpaceRole {
    /// True for a role this program does not know.
    pub const fn is_unknown(self) -> bool {
        matches!(self, SpaceRole::Unknown)
    }
}

/// A word that names no role this program can set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownRole {
    /// `"server"` or `"space"`.
    pub kind: &'static str,
    /// The text that was given.
    pub text: String,
}

impl fmt::Display for UnknownRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let words = if self.kind == "server" {
            "`viewer`, `publisher` or `admin`"
        } else {
            "`viewer`, `collaborator` or `owner`"
        };
        write!(
            f,
            "`{}` is not a {} role; use {words}",
            self.text, self.kind
        )
    }
}

impl std::error::Error for UnknownRole {}

impl FromStr for ServerRole {
    type Err = UnknownRole;

    fn from_str(text: &str) -> Result<Self, UnknownRole> {
        match text {
            "viewer" => Ok(ServerRole::Viewer),
            "publisher" => Ok(ServerRole::Publisher),
            "admin" => Ok(ServerRole::Admin),
            _ => Err(UnknownRole {
                kind: "server",
                text: text.to_owned(),
            }),
        }
    }
}

impl FromStr for SpaceRole {
    type Err = UnknownRole;

    fn from_str(text: &str) -> Result<Self, UnknownRole> {
        match text {
            "viewer" => Ok(SpaceRole::Viewer),
            "collaborator" => Ok(SpaceRole::Collaborator),
            "owner" => Ok(SpaceRole::Owner),
            _ => Err(UnknownRole {
                kind: "space",
                text: text.to_owned(),
            }),
        }
    }
}

/// What an access rule names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    User,
    Group,
}

/// A phase of a deployment, as the CLI shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Before the deployment exists; an error of the bundle upload.
    Upload,
    /// A foreign bundle is turned into a bundle of this Hub (stage 3b).
    Convert,
    Plan,
    Restore,
    /// The command that runs once before the first instance (EL5).
    Migrate,
    Start,
    Activate,
}

impl Phase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Phase::Upload => "upload",
            Phase::Convert => "convert",
            Phase::Plan => "plan",
            Phase::Restore => "restore",
            Phase::Migrate => "migrate",
            Phase::Start => "start",
            Phase::Activate => "activate",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a line of output came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
    /// A line the Hub wrote itself, for example which environment it reused.
    Hub,
}

/// An error as the body of a response, and as the `error` of a deployment
/// or change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    /// One sentence for a person.
    pub message: String,
    pub fault: Fault,
    /// Structured detail whose shape depends on the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
    /// The deployment phase that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    /// The last lines of the log that explains the error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_tail: Vec<String>,
    /// The id of the request, as the server's log has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

impl ErrorBody {
    #[must_use]
    pub fn phase(mut self, phase: Phase) -> Self {
        self.phase = Some(phase);
        self
    }

    #[must_use]
    pub fn log_tail(mut self, lines: Vec<String>) -> Self {
        self.log_tail = lines;
        self
    }

    #[must_use]
    pub fn request_id(mut self, id: impl Into<String>) -> Self {
        self.request_id = Some(id.into());
        self
    }

    /// The HTTP status of a response with this body. Codes that are not
    /// themselves a response answer `500`.
    pub fn http_status(&self) -> u16 {
        self.code.http_status().unwrap_or(500)
    }

    /// The error without what belongs to the response.
    pub fn into_error(self) -> Error {
        Error {
            code: self.code,
            fault: self.fault,
            message: self.message,
            detail: self.detail,
            internal: None,
        }
    }
}

impl From<Error> for ErrorBody {
    fn from(e: Error) -> Self {
        Self {
            code: e.code,
            message: e.message,
            fault: e.fault,
            detail: e.detail,
            phase: None,
            log_tail: Vec::new(),
            request_id: None,
        }
    }
}

/// One server-sent event on the wire.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseFrame {
    /// The event type; empty for the default type, `message`.
    pub event: String,
    pub data: String,
    /// The event's id, if it has one.
    pub id: Option<String>,
}

impl SseFrame {
    /// A frame whose data is the JSON of `payload`.
    pub fn json(event: &str, payload: &impl Serialize) -> Self {
        Self {
            event: event.to_owned(),
            // The payload types of this crate always serialise.
            data: serde_json::to_string(payload).unwrap_or_default(),
            id: None,
        }
    }

    /// The frame as bytes of an event stream, ending with its blank line.
    pub fn encode(&self) -> String {
        // A line break inside a field would end the field, or the frame.
        let one_line = |text: &str| text.replace(['\r', '\n'], " ");
        let mut out = String::new();
        if !self.event.is_empty() {
            out.push_str("event: ");
            out.push_str(&one_line(&self.event));
            out.push('\n');
        }
        if let Some(id) = &self.id {
            out.push_str("id: ");
            out.push_str(&one_line(id));
            out.push('\n');
        }
        for line in self.data.split('\n') {
            out.push_str("data: ");
            out.push_str(line.trim_end_matches('\r'));
            out.push('\n');
        }
        out.push('\n');
        out
    }

    /// The data read as JSON.
    pub fn parse<'a, T: Deserialize<'a>>(&'a self) -> Result<T, serde_json::Error> {
        serde_json::from_str(&self.data)
    }
}

/// A comment line that keeps an idle event stream open through proxies.
pub const SSE_KEEP_ALIVE: &str = ": keep-alive\n\n";

/// Reads frames from the bytes of an event stream as they arrive. A line
/// ends at `\n`, at `\r\n` or at a lone `\r`.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    /// The last byte taken was a `\r` that ended a line: a `\n` right
    /// after it belongs to the same line end.
    after_cr: bool,
    frame: SseFrame,
    has_data: bool,
    seen_field: bool,
}

impl SseDecoder {
    /// A frame larger than this is not buffered: the stream is refused.
    pub const MAX_LINE: usize = 1024 * 1024;

    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next bytes and returns the frames they complete. An error
    /// means a line grew past [`Self::MAX_LINE`]; stop reading the stream.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>, SseTooLong> {
        let bytes = match bytes {
            [] => bytes,
            [first, rest @ ..] => {
                let same_end = std::mem::take(&mut self.after_cr) && *first == b'\n';
                if same_end { rest } else { bytes }
            }
        };
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut start = 0;
        while let Some(len) = self.buffer[start..]
            .iter()
            .position(|b| matches!(b, b'\n' | b'\r'))
        {
            let end = start + len;
            let line = String::from_utf8_lossy(&self.buffer[start..end]).into_owned();
            start = end + 1;
            if self.buffer[end] == b'\r' {
                match self.buffer.get(start) {
                    Some(b'\n') => start += 1,
                    Some(_) => {}
                    None => self.after_cr = true,
                }
            }
            if let Some(frame) = self.line(&line) {
                frames.push(frame);
            }
        }
        self.buffer.drain(..start);
        if self.buffer.len() > Self::MAX_LINE || self.frame.data.len() > Self::MAX_LINE {
            return Err(SseTooLong);
        }
        Ok(frames)
    }

    fn line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            let frame = std::mem::take(&mut self.frame);
            let complete = self.seen_field;
            self.has_data = false;
            self.seen_field = false;
            return complete.then_some(frame);
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.frame.event = value.to_owned(),
            "id" => self.frame.id = Some(value.to_owned()),
            "data" => {
                if self.has_data {
                    self.frame.data.push('\n');
                }
                self.frame.data.push_str(value);
                self.has_data = true;
            }
            _ => return None,
        }
        self.seen_field = true;
        None
    }
}

/// An event stream sent a line longer than a client accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SseTooLong;

impl fmt::Display for SseTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server sent an event larger than 1 MiB; the stream was closed")
    }
}

impl std::error::Error for SseTooLong {}

/// Every route of the API, in the order of the specification's table.
pub const ROUTES: &[Route] = &[
    meta::GET,
    auth::TOKEN,
    auth::PASSWORD,
    auth::DASHBOARD_TOKEN,
    auth::DASHBOARD_RENEW,
    reviews::CREATE,
    reviews::GET,
    users::ME,
    spaces::LIST,
    spaces::CREATE,
    spaces::GET,
    spaces::UPDATE,
    spaces::DELETE,
    bundles::UPLOAD,
    deployments::CREATE,
    deployments::LIST,
    deployments::GET,
    deployments::CANCEL,
    deployments::LOG,
    versions::LIST,
    versions::ACTIVATE,
    runs::CREATE,
    runs::LIST,
    runs::GET,
    runs::CANCEL,
    runs::LOG,
    runs::OUTPUTS,
    changes::GET,
    instances::LIST,
    instances::RESTART,
    caches::CLEAR,
    logs::LOGS,
    logs::EVENTS,
    logs::HUB_EVENTS,
    access::GET,
    access::PUT,
    secrets::LIST,
    secrets::PUT,
    secrets::DELETE,
    content_types::LIST,
    content_types::DETECT,
    users::LIST,
    users::CREATE,
    users::GET,
    users::UPDATE,
    users::DELETE,
    groups::LIST,
    groups::CREATE,
    groups::GET,
    groups::PUT,
    groups::DELETE,
    roles::PERMISSIONS,
    roles::LIST,
    roles::GET,
    roles::CREATE,
    roles::UPDATE,
    roles::DELETE,
    tokens::LIST,
    tokens::GET,
    tokens::CREATE,
    tokens::DELETE,
    admin::STATUS,
    admin::BINARIES,
    // Stage 2a.
    device::START,
    device::TOKEN,
    identities::LIST,
    identities::CREATE,
    identities::DELETE,
    addresses::LIST,
    addresses::ADD,
    addresses::REMOVE,
    addresses::SET_PRIMARY,
    // Stage 2a.4.
    content_types::CHECK,
    content_types::RELOAD,
    // Stage 2b.2.
    integrations::LIST,
    integrations::CREATE,
    integrations::DISCOVER,
    integrations::GET,
    integrations::UPDATE,
    integrations::DELETE,
    integrations::MY_CONNECTIONS,
    integrations::DISCONNECT_MINE,
    integrations::DISCONNECT_USER,
    sources::GET,
    sources::PUT,
    sources::DELETE,
    // Stage 3a.1.
    schedules::GET,
    schedules::PUT,
    schedules::DELETE,
    schedules::PAUSE,
    schedules::RESUME,
    // Stage 3a.2.
    mail::GET,
    mail::PUT,
    mail::ME,
    mail::TEST,
    // Stage 3b.1.
    secrets::BATCH,
    foreign_bundles::UPLOAD,
    interpreters::LIST,
    // Stage 3d.1.
    params::GET,
    // Stage 3d.2.
    variants::LIST,
    // Stage 4.
    backends::LIST,
    backends::SET_STATE,
    rebuilds::CREATE,
    rebuilds::GET,
    rebuilds::CANCEL,
    // Stage 4.3.
    images::LIST,
    // Stage 5, milestone 5.2.
    nodes::LIST,
    nodes::CONFIRMATION,
    nodes::CONFIRM,
    nodes::DRAIN,
    // The follow switch of a source, and the Hub socket's attachments,
    // which the Hub mounts on its API too.
    sources::UNFOLLOW,
    hub_socket::LIST_ATTACHMENTS,
    hub_socket::ATTACH,
    hub_socket::DETACH,
    hub_socket::APPROVE,
    hub_socket::MY_GRANTS,
    hub_socket::WITHDRAW_GRANT,
    // Webhooks, W4.
    hooks::NOTIFY_GET,
    hooks::NOTIFY_PUT,
    hooks::NOTIFY_ROTATE,
    hooks::NOTIFY_TEST,
    hooks::NOTIFY_DELETE,
    // Galaxies, GX1.
    galaxies::LIST,
    galaxies::CREATE,
    galaxies::GET,
    galaxies::UPDATE,
    galaxies::DELETE,
    galaxies::MEMBERS,
    galaxies::PUT_MEMBER,
    galaxies::DELETE_MEMBER,
    galaxies::EVENTS,
    galaxies::PUT_BOUNDS,
    galaxies::SPACES,
    galaxies::CREATE_SPACE,
    galaxies::ADOPT,
    galaxies::PUT_OFFER,
    galaxies::DELETE_OFFER,
    galaxies::SPACE_OFFERS,
    galaxies::OFFERS,
    galaxies::ACCEPT,
    galaxies::DECLINE,
    galaxies::VOLUMES,
    galaxies::VOLUME,
    galaxies::CREATE_VOLUME,
    galaxies::UPDATE_VOLUME,
    galaxies::DELETE_VOLUME,
    galaxies::RESTORE_VOLUME,
    galaxies::PUT_MOUNT,
    galaxies::DELETE_MOUNT,
];

#[cfg(test)]
pub(crate) mod testing {
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    /// Checks that `value` is exactly `json`, both ways.
    pub fn round_trip<T>(value: &T, json: serde_json::Value)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_value(value).unwrap(), json);
        assert_eq!(&serde_json::from_value::<T>(json).unwrap(), value);
    }

    /// Checks that a request type refuses a field it does not know.
    pub fn refuses_unknown<T: DeserializeOwned + std::fmt::Debug>(mut json: serde_json::Value) {
        serde_json::from_value::<T>(json.clone()).expect("the request is valid without the extra");
        json["surprise"] = serde_json::json!(1);
        let err = serde_json::from_value::<T>(json).unwrap_err().to_string();
        assert!(err.contains("unknown field `surprise`"), "{err}");
    }

    pub fn ts(text: &str) -> super::Timestamp {
        text.parse().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn every_route_is_under_the_prefix_and_appears_once() {
        let mut seen = HashSet::new();
        for route in ROUTES {
            assert!(route.path.starts_with("/api/v1/"), "{}", route.path);
            assert!(route.relative().starts_with('/'));
            assert!(!route.relative().starts_with("/api"));
            assert!(seen.insert((route.method, route.path)), "{route:?} twice");
        }
        assert_eq!(ROUTES.len(), 149);
    }

    #[test]
    fn only_updates_of_mutable_resources_take_if_match() {
        let with: Vec<_> = ROUTES.iter().filter(|r| r.if_match).collect();
        assert_eq!(
            with,
            [
                &spaces::UPDATE,
                &access::PUT,
                &users::UPDATE,
                &groups::PUT,
                &roles::UPDATE,
                &mail::PUT,
                &hooks::NOTIFY_PUT,
                &galaxies::UPDATE,
                &galaxies::DELETE,
                &galaxies::PUT_MEMBER,
                &galaxies::DELETE_MEMBER,
                &galaxies::PUT_BOUNDS,
                &galaxies::UPDATE_VOLUME,
                &galaxies::DELETE_VOLUME,
            ]
        );
    }

    #[test]
    fn a_template_is_filled_in_order_with_encoded_segments() {
        assert_eq!(
            fill("/a/{x}/b/{y}", &["one", "t w/o"]).unwrap(),
            "/a/one/b/t%20w%2Fo"
        );
        assert_eq!(encode_segment("ä?%#~._-"), "%C3%A4%3F%25%23~._-");
        assert_eq!(fill("/plain", &[]).unwrap(), "/plain");
    }

    #[test]
    fn a_template_refuses_the_wrong_number_of_arguments_and_empty_ones() {
        assert_eq!(fill("/a/{x}", &[]), None);
        assert_eq!(fill("/a/{x}", &["1", "2"]), None);
        // An empty segment would turn `/spaces/{name}` into the list route.
        assert_eq!(fill("/a/{x}", &[""]), None);
        assert_eq!(fill("/a/{x", &["1"]), None);
    }

    #[test]
    fn a_dot_segment_cannot_climb_out_of_its_route() {
        // `..` stays a segment of its own; with a slash it is encoded.
        assert_eq!(fill("/a/{x}/log", &["../b"]).unwrap(), "/a/..%2Fb/log");
    }

    #[test]
    fn a_page_query_names_only_what_is_set() {
        assert_eq!(PageQuery::default().to_query(), "");
        let q = PageQuery {
            limit: Some(10),
            after: Some("a b&c".into()),
        };
        assert_eq!(q.to_query(), "?limit=10&after=a%20b%26c");
        round_trip(&q, json!({"limit": 10, "after": "a b&c"}));
        refuses_unknown::<PageQuery>(json!({"limit": 10}));
    }

    #[test]
    fn the_page_limit_has_a_default_and_bounds() {
        assert_eq!(page_limit(None), 50);
        assert_eq!(page_limit(Some(0)), 1);
        assert_eq!(page_limit(Some(200)), 200);
        assert_eq!(page_limit(Some(100_000)), 200);
    }

    #[test]
    fn a_page_has_items_and_next() {
        round_trip(
            &Page {
                items: vec![1, 2],
                next: Some("0193".to_owned()),
            },
            json!({"items": [1, 2], "next": "0193"}),
        );
        round_trip(
            &Page::<u8>::last(vec![]),
            json!({"items": [], "next": null}),
        );
    }

    #[test]
    fn if_match_carries_the_bare_revision() {
        assert_eq!(if_match_value(12), "12");
        assert_eq!(parse_if_match("12"), Some(12));
        assert_eq!(parse_if_match(" \"12\" "), Some(12));
        for bad in ["", "*", "W/\"12\"", "-1", "1.5", "twelve", "\"\"", "12, 13"] {
            assert_eq!(parse_if_match(bad), None, "{bad}");
        }
        assert_eq!(parse_if_match("99999999999999999999999"), None);
    }

    #[test]
    fn a_timestamp_is_rfc_3339_in_utc_with_milliseconds() {
        assert_eq!(
            Timestamp::from_millis(0).to_string(),
            "1970-01-01T00:00:00.000Z"
        );
        let t = Timestamp::from_millis(1_795_953_600_123);
        assert_eq!(t.to_string(), "2026-11-29T12:00:00.123Z");
        round_trip(&t, json!("2026-11-29T12:00:00.123Z"));
        assert_eq!(
            Timestamp::from_millis(-1).to_string(),
            "1969-12-31T23:59:59.999Z"
        );
        // A leap day, and the day after February in a common year.
        assert_eq!(ts("2024-02-29T00:00:00Z").as_millis(), 1_709_164_800_000);
        assert_eq!(ts("2025-03-01T00:00:00Z").as_millis(), 1_740_787_200_000);
    }

    #[test]
    fn a_timestamp_is_read_with_offsets_and_any_precision() {
        let want = ts("2026-11-29T12:00:00Z");
        assert_eq!(ts("2026-11-29T13:00:00+01:00"), want);
        assert_eq!(ts("2026-11-29T06:30:00.000000-05:30"), want);
        assert_eq!(ts("2026-11-29t12:00:00.0z"), want);
        assert_eq!(
            ts("2026-11-29T12:00:00.123456789Z").as_millis(),
            want.as_millis() + 123
        );
        assert_eq!(
            ts("2026-11-29T12:00:00.5Z").as_millis(),
            want.as_millis() + 500
        );
    }

    #[test]
    fn every_day_of_four_centuries_survives_printing_and_reading() {
        let mut t = ts("1900-01-01T23:59:59.999Z").as_millis();
        let end = ts("2300-01-01T00:00:00Z").as_millis();
        while t < end {
            let text = Timestamp::from_millis(t).to_string();
            assert_eq!(text.parse::<Timestamp>().unwrap().as_millis(), t, "{text}");
            t += DAY_MS;
        }
    }

    #[test]
    fn a_text_that_is_not_a_time_is_refused() {
        for bad in [
            "",
            "2026-11-29",
            "2026-11-29T12:00:00",
            "2026-02-30T12:00:00Z",
            "2025-02-29T12:00:00Z",
            "2026-13-01T12:00:00Z",
            "2026-11-29T24:00:00Z",
            "2026-11-29T12:60:00Z",
            "2026-11-29T12:00:00.Z",
            "2026-11-29T12:00:00+0100",
            "2026-11-29T12:00:00+25:00",
            "2026-11-29T12:00:00Zjunk",
            "２０２６-11-29T12:00:00Z",
            "1795953600",
        ] {
            assert!(bad.parse::<Timestamp>().is_err(), "{bad}");
        }
        assert!(serde_json::from_value::<Timestamp>(json!(1_795_953_600)).is_err());
    }

    #[test]
    fn roles_are_ordered_from_least_to_most() {
        assert!(ServerRole::Viewer < ServerRole::Publisher);
        assert!(ServerRole::Publisher < ServerRole::Admin);
        assert!(SpaceRole::Viewer < SpaceRole::Collaborator);
        assert!(SpaceRole::Collaborator < SpaceRole::Owner);
        round_trip(&ServerRole::Publisher, json!("publisher"));
        round_trip(&SpaceRole::Collaborator, json!("collaborator"));
        round_trip(&PrincipalKind::Group, json!("group"));
        assert_eq!(
            serde_json::from_value::<ServerRole>(json!("root")).unwrap(),
            ServerRole::Unknown
        );
    }

    #[test]
    fn a_role_this_program_does_not_know_reads_as_unknown_and_is_never_parsed_from_text() {
        const K2: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";
        assert_eq!(
            serde_json::from_value::<ServerRole>(json!("log-reader")).unwrap(),
            ServerRole::Unknown
        );
        assert_eq!(
            serde_json::from_value::<SpaceRole>(json!(K2)).unwrap(),
            SpaceRole::Unknown
        );
        assert_eq!(
            serde_json::to_value(ServerRole::Unknown).unwrap(),
            json!("unknown")
        );
        assert_eq!(
            serde_json::to_value(SpaceRole::Unknown).unwrap(),
            json!("unknown")
        );
        assert!(ServerRole::Unknown < ServerRole::Viewer && SpaceRole::Unknown < SpaceRole::Viewer);
        for text in ["unknown", "root", "Admin", " admin", "", "owner"] {
            assert!(text.parse::<ServerRole>().is_err(), "{text:?}");
        }
        for text in ["unknown", "Viewer", "admin", ""] {
            assert!(text.parse::<SpaceRole>().is_err(), "{text:?}");
        }
        assert_eq!("publisher".parse::<ServerRole>(), Ok(ServerRole::Publisher));
        assert_eq!(
            "collaborator".parse::<SpaceRole>(),
            Ok(SpaceRole::Collaborator)
        );
        assert!(ServerRole::Unknown.is_unknown() && !SpaceRole::Owner.is_unknown());
        assert!(
            "root"
                .parse::<ServerRole>()
                .unwrap_err()
                .to_string()
                .contains("`viewer`, `publisher` or `admin`")
        );
    }

    #[test]
    fn an_error_body_has_the_shape_of_the_specification() {
        let body = ErrorBody::from(Error::new(
            ErrorCode::RestorePackageBuildFailed,
            "Building package 'xyz' failed.",
        ))
        .phase(Phase::Restore)
        .log_tail(vec!["a".into(), "b".into()])
        .request_id("0193");
        round_trip(
            &body,
            json!({
                "code": "restore.package_build_failed",
                "message": "Building package 'xyz' failed.",
                "fault": "bundle", "phase": "restore",
                "log_tail": ["a", "b"], "request_id": "0193"
            }),
        );
        assert_eq!(body.http_status(), 500);
        assert_eq!(body.into_error().code, ErrorCode::RestorePackageBuildFailed);
    }

    #[test]
    fn a_plain_error_body_has_only_the_three_fields_and_its_status() {
        let body = ErrorBody::from(Error::new(ErrorCode::ConflictRevision, "Stale."));
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            json!({"code": "conflict.revision", "message": "Stale.", "fault": "caller"})
        );
        assert_eq!(body.http_status(), 409);
        // A newer server may add fields.
        let newer =
            json!({"code": "auth.forbidden", "message": "No.", "fault": "caller", "hint": 1});
        assert_eq!(
            serde_json::from_value::<ErrorBody>(newer).unwrap().code,
            ErrorCode::AuthForbidden
        );
    }

    #[test]
    fn a_frame_is_written_as_an_event_stream_and_read_back() {
        let frame = SseFrame::json("line", &json!({"text": "hi"}));
        let wire = frame.encode();
        assert_eq!(wire, "event: line\ndata: {\"text\":\"hi\"}\n\n");
        let mut decoder = SseDecoder::new();
        assert_eq!(decoder.push(wire.as_bytes()).unwrap(), vec![frame]);
    }

    #[test]
    fn frames_are_read_across_any_split_of_the_bytes() {
        let frames = vec![
            SseFrame {
                event: "a".into(),
                data: "one\ntwo".into(),
                id: Some("7".into()),
            },
            SseFrame {
                event: String::new(),
                data: "ünï".into(),
                id: None,
            },
        ];
        let wire: String = frames.iter().map(SseFrame::encode).collect();
        let wire = format!("{SSE_KEEP_ALIVE}{wire}");
        for cut in 0..=wire.len() {
            let mut decoder = SseDecoder::new();
            let mut got = decoder.push(&wire.as_bytes()[..cut]).unwrap();
            got.extend(decoder.push(&wire.as_bytes()[cut..]).unwrap());
            assert_eq!(got, frames, "cut at {cut}");
        }
    }

    #[test]
    fn a_decoder_reads_carriage_returns_and_skips_unknown_fields() {
        let mut decoder = SseDecoder::new();
        let got = decoder
            .push(b"retry: 5\r\nevent:x\r\ndata:no space\r\n\r\n\r\n: note\n\n")
            .unwrap();
        assert_eq!(
            got,
            vec![SseFrame {
                event: "x".into(),
                data: "no space".into(),
                id: None
            }]
        );
    }

    /// One stream in the three spellings of a line end: `\n`, `\r\n`, `\r`.
    fn in_each_spelling(text: &str) -> [Vec<u8>; 3] {
        ["\n", "\r\n", "\r"].map(|end| text.replace('\n', end).into_bytes())
    }

    #[test]
    fn a_line_ends_at_cr_lf_or_both_wherever_the_bytes_are_cut() {
        // Comments, a field without a value, two lines of data, and blank
        // lines that complete nothing.
        let text = ": note\n\nevent: a\nid: 7\ndata: one\ndata: two\n\n\n\
                    data\n\nretry: 5\nevent: b\ndata: ünï\n\n";
        let frame = |event: &str, data: &str, id: Option<&str>| SseFrame {
            event: event.into(),
            data: data.into(),
            id: id.map(str::to_owned),
        };
        let frames = vec![
            frame("a", "one\ntwo", Some("7")),
            frame("", "", None),
            frame("b", "ünï", None),
        ];
        for wire in in_each_spelling(text) {
            let shown = String::from_utf8_lossy(&wire).into_owned();
            for cut in 0..=wire.len() {
                let mut decoder = SseDecoder::new();
                let mut got = decoder.push(&wire[..cut]).unwrap();
                // A piece without bytes changes nothing.
                got.extend(decoder.push(b"").unwrap());
                got.extend(decoder.push(&wire[cut..]).unwrap());
                assert_eq!(got, frames, "{shown:?} cut at {cut}");
            }
            let mut decoder = SseDecoder::new();
            let got: Vec<SseFrame> = wire
                .iter()
                .flat_map(|byte| decoder.push(&[*byte]).unwrap())
                .collect();
            assert_eq!(got, frames, "{shown:?} byte by byte");
        }
    }

    #[test]
    fn a_lone_carriage_return_ends_its_line_at_once() {
        // The frame does not wait for the byte after its blank line.
        let mut decoder = SseDecoder::new();
        assert_eq!(decoder.push(b"data: x\r\r").unwrap().len(), 1);
        // One `\n` belongs to it; the next one is a line of its own.
        assert!(decoder.push(b"\n").unwrap().is_empty());
        assert!(decoder.push(b"data: y\r").unwrap().is_empty());
        assert_eq!(decoder.push(b"\n\n").unwrap().len(), 1);
    }

    #[test]
    fn a_line_past_the_limit_is_refused_with_any_line_end() {
        const MAX: usize = SseDecoder::MAX_LINE;
        for end in ["\n", "\r\n", "\r"] {
            // The line comes before its end, and its end byte by byte.
            let refused = |length: usize| {
                let mut decoder = SseDecoder::new();
                let line = vec![b'x'; length];
                let mut pieces = line.chunks(64 * 1024).chain(end.as_bytes().chunks(1));
                pieces.any(|piece| decoder.push(piece).is_err())
            };
            assert!(!refused(MAX), "{end:?}: a line of exactly the limit");
            assert!(refused(MAX + 1), "{end:?}: one byte more");
            // In one piece, data past the limit is refused as well.
            let wire = format!("data: {}{end}", "y".repeat(MAX + 1));
            assert!(SseDecoder::new().push(wire.as_bytes()).is_err(), "{end:?}");
            // The limit is for one line, not for the stream.
            let wire = format!("data: {}{end}{end}", "z".repeat(64 * 1024));
            let mut decoder = SseDecoder::new();
            for _ in 0..40 {
                assert_eq!(decoder.push(wire.as_bytes()).unwrap().len(), 1, "{end:?}");
            }
        }
    }

    #[test]
    fn a_line_break_in_a_field_cannot_forge_a_second_event() {
        let frame = SseFrame {
            event: "line\n\nevent: result".into(),
            data: "a\r\nb".into(),
            id: Some("1\ndata: x".into()),
        };
        let mut decoder = SseDecoder::new();
        let got = decoder.push(frame.encode().as_bytes()).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].event, "line  event: result");
        assert_eq!(got[0].data, "a\nb");
    }

    #[test]
    fn an_endless_line_is_refused() {
        let mut decoder = SseDecoder::new();
        let chunk = vec![b'x'; 64 * 1024];
        let mut refused = false;
        for _ in 0..32 {
            if decoder.push(&chunk).is_err() {
                refused = true;
                break;
            }
        }
        assert!(refused);

        let mut decoder = SseDecoder::new();
        let line = format!("data: {}\n", "y".repeat(1000));
        assert!((0..2000).any(|_| decoder.push(line.as_bytes()).is_err()));
    }
}
