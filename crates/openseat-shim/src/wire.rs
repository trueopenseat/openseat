//! The frames of the launcher–agent socket (stage 6, §4 "Messages").
//!
//! The launcher, which is the shim's `exec` mode, and the agent of the
//! Kubernetes kind talk over one Unix socket, `agent.sock`, in the pod's
//! shared directory. Both sides use this module, so there is one
//! definition of the frames. It is blocking (`std::io::Read` and `Write`),
//! because the launcher is synchronous and built static; the agent, which
//! is asynchronous, reads the five header bytes and the payload itself and
//! hands them to [`parse_header`] and [`Frame::decode`].
//!
//! A frame is a one-byte type, a four-byte big-endian length and the
//! payload, at most [`MAX_PAYLOAD`] bytes (64 KiB; an `env` frame, up to
//! [`MAX_ENV_PAYLOAD`], 2 MiB). The payload is JSON,
//! except for [`Frame::Out`], whose payload is one byte for the stream
//! (1 output, 2 errors) and then the raw bytes.
//!
//! The shim may depend on `rustix` and `nix` only (C82), so the JSON here
//! is written by hand: a small parser for the frames' own shapes (objects,
//! arrays, strings, integers, booleans, `null`; no fractions), with a
//! depth limit and no allocation from a length the peer chose beyond the
//! frame's own size. The bytes of an environment value are base64 in JSON.
//!
//! | Frame | Type | From | Payload |
//! | --- | --- | --- | --- |
//! | `hello` | 1 | launcher | `{"version":1,"pid":1}` |
//! | `env` | 2 | agent, once | `{"entries":[{"name":"A","value":"<base64>"}]}` |
//! | `started` | 3 | launcher | `{"pid":42}` |
//! | `out` | 4 | launcher | stream byte, then raw bytes |
//! | `exec_failed` | 5 | launcher | `{"errno":"ENOENT","command":"x"}` |
//! | `stop` | 6 | agent | `{"grace_ms":10000}` |
//! | `stop_result` | 7 | launcher | `{"term_sent":true,"kill_sent":false,"ended":true,"refused":[{"signal":"TERM","errno":"EPERM"}]}` |
//! | `signal_refused` | 8 | launcher | `{"signal":"TERM","target":"group","errno":"EPERM"}` |
//! | `ended` | 9 | launcher | `{"code":0,"deadline":false}` or `{"signal":9,"deadline":true}` |
//!
//! Unknown fields in a payload are ignored; a missing field, a field of
//! the wrong kind, a number out of range or invalid UTF-8 is refused.

use std::fmt;
use std::io::{self, Read, Write};

/// The version of the frames. The launcher's `hello` carries it; the
/// agent refuses a launcher whose version it does not know.
pub const VERSION: u32 = 1;

/// The most a frame's payload may hold, except for [`Frame::Env`].
pub const MAX_PAYLOAD: usize = 64 * 1024;

/// The most an `env` frame's payload may hold: the environment's raw
/// values are at most 1 MiB (the environment file's limit), which base64
/// and JSON bring to under 2 MiB.
pub const MAX_ENV_PAYLOAD: usize = 2 * 1024 * 1024;

/// The limit of a frame of this type.
pub fn max_payload(ty: u8) -> usize {
    if ty == T_ENV {
        MAX_ENV_PAYLOAD
    } else {
        MAX_PAYLOAD
    }
}

/// The bytes of a frame's header: the type and the length.
pub const HEADER_LEN: usize = 5;

/// The stream an [`Frame::Out`] carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Output = 1,
    Errors = 2,
}

/// One entry of the environment the agent hands over.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvEntry {
    pub name: String,
    pub value: Vec<u8>,
}

/// The name alone: the value may be a secret.
impl std::fmt::Debug for EnvEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvEntry")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A signal a launcher could not send, with the error's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    /// The signal's name without `SIG`: `TERM`, `KILL`.
    pub signal: String,
    /// The error's name: `EPERM`.
    pub errno: String,
}

/// What the launcher did on a `stop` (C53).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StopResult {
    pub term_sent: bool,
    pub kill_sent: bool,
    pub ended: bool,
    /// Every signal that was refused, in order; empty when none was.
    pub refused: Vec<Refused>,
}

/// A signal the launcher sent that was refused (C49).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalRefused {
    pub signal: String,
    /// `group` (the workload's process group) or `child`.
    pub target: String,
    pub errno: String,
}

/// How the workload ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ended {
    /// The exit code, when the workload exited.
    pub code: Option<i32>,
    /// The signal that ended it, when one did.
    pub signal: Option<i32>,
    /// Whether the run's deadline ended it.
    pub deadline: bool,
}

/// A frame of the socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// Launcher: its version and its PID in the container (1).
    Hello { version: u32, pid: u32 },
    /// Agent, once: the environment for the workload.
    Env { entries: Vec<EnvEntry> },
    /// Launcher: the workload's PID.
    Started { pid: u32 },
    /// Launcher: a piece of the workload's output.
    Out { stream: Stream, data: Vec<u8> },
    /// Launcher: the command could not be executed. `errno` is the error's
    /// name (`ENOEXEC` for an exec format error, `ENOENT`, `EACCES`, ...).
    ExecFailed { errno: String, command: String },
    /// Agent: stop the workload, with this grace.
    Stop { grace_ms: u64 },
    /// Launcher: what the stop did.
    StopResult(StopResult),
    /// Launcher: a signal it sent was refused.
    SignalRefused(SignalRefused),
    /// Launcher: the workload ended; the launcher then exits.
    Ended(Ended),
}

/// Why a frame could not be read, written or understood.
#[derive(Debug)]
pub enum WireError {
    /// The socket failed.
    Io(io::Error),
    /// The stream ended inside a frame.
    Truncated,
    /// A frame's length is above [`MAX_PAYLOAD`] (the length it claimed or
    /// the size of what was to be written).
    TooLarge(usize),
    /// The type byte is not a frame's.
    UnknownType(u8),
    /// The payload is not what the frame's type says; the text says what.
    Malformed(String),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Io(e) => write!(f, "socket: {e}"),
            WireError::Truncated => f.write_str("the stream ended inside a frame"),
            WireError::TooLarge(n) => {
                write!(
                    f,
                    "a frame of {n} bytes is above the limit of {MAX_PAYLOAD}"
                )
            }
            WireError::UnknownType(t) => write!(f, "unknown frame type {t}"),
            WireError::Malformed(m) => write!(f, "malformed frame: {m}"),
        }
    }
}

impl std::error::Error for WireError {}

impl From<io::Error> for WireError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            WireError::Truncated
        } else {
            WireError::Io(e)
        }
    }
}

fn bad<T>(what: impl Into<String>) -> Result<T, WireError> {
    Err(WireError::Malformed(what.into()))
}

pub const T_HELLO: u8 = 1;
pub const T_ENV: u8 = 2;
pub const T_STARTED: u8 = 3;
pub const T_OUT: u8 = 4;
pub const T_EXEC_FAILED: u8 = 5;
pub const T_STOP: u8 = 6;
pub const T_STOP_RESULT: u8 = 7;
pub const T_SIGNAL_REFUSED: u8 = 8;
pub const T_ENDED: u8 = 9;

/// Reads a frame header: the type and the payload's length. Refuses an
/// unknown type and a length above [`MAX_PAYLOAD`], before any payload is
/// read or allocated.
pub fn parse_header(h: &[u8; HEADER_LEN]) -> Result<(u8, usize), WireError> {
    let ty = h[0];
    if !(T_HELLO..=T_ENDED).contains(&ty) {
        return Err(WireError::UnknownType(ty));
    }
    let len = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    if len > max_payload(ty) {
        return Err(WireError::TooLarge(len));
    }
    Ok((ty, len))
}

impl Frame {
    /// The frame's type byte.
    pub fn type_byte(&self) -> u8 {
        match self {
            Frame::Hello { .. } => T_HELLO,
            Frame::Env { .. } => T_ENV,
            Frame::Started { .. } => T_STARTED,
            Frame::Out { .. } => T_OUT,
            Frame::ExecFailed { .. } => T_EXEC_FAILED,
            Frame::Stop { .. } => T_STOP,
            Frame::StopResult(_) => T_STOP_RESULT,
            Frame::SignalRefused(_) => T_SIGNAL_REFUSED,
            Frame::Ended(_) => T_ENDED,
        }
    }

    /// The frame's payload. Refused when it is above [`MAX_PAYLOAD`].
    pub fn payload(&self) -> Result<Vec<u8>, WireError> {
        let p = match self {
            Frame::Hello { version, pid } => {
                Obj::new().num("version", *version).num("pid", *pid).done()
            }
            Frame::Env { entries } => {
                let mut s = String::from("{\"entries\":[");
                for (i, e) in entries.iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    s.push_str("{\"name\":");
                    put_str(&mut s, &e.name);
                    s.push_str(",\"value\":");
                    put_str(&mut s, &b64_encode(&e.value));
                    s.push('}');
                }
                s.push_str("]}");
                s
            }
            Frame::Started { pid } => Obj::new().num("pid", *pid).done(),
            Frame::Out { stream, data } => {
                if data.len() + 1 > MAX_PAYLOAD {
                    return Err(WireError::TooLarge(data.len() + 1));
                }
                let mut v = Vec::with_capacity(data.len() + 1);
                v.push(*stream as u8);
                v.extend_from_slice(data);
                return Ok(v);
            }
            Frame::ExecFailed { errno, command } => Obj::new()
                .str("errno", errno)
                .str("command", command)
                .done(),
            Frame::Stop { grace_ms } => Obj::new().num("grace_ms", *grace_ms).done(),
            Frame::StopResult(r) => {
                let mut s = Obj::new()
                    .boolean("term_sent", r.term_sent)
                    .boolean("kill_sent", r.kill_sent)
                    .boolean("ended", r.ended)
                    .done();
                s.pop();
                s.push_str(",\"refused\":[");
                for (i, x) in r.refused.iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    s.push_str(
                        &Obj::new()
                            .str("signal", &x.signal)
                            .str("errno", &x.errno)
                            .done(),
                    );
                }
                s.push_str("]}");
                s
            }
            Frame::SignalRefused(r) => Obj::new()
                .str("signal", &r.signal)
                .str("target", &r.target)
                .str("errno", &r.errno)
                .done(),
            Frame::Ended(e) => {
                let mut o = Obj::new();
                if let Some(c) = e.code {
                    o = o.num("code", c);
                }
                if let Some(s) = e.signal {
                    o = o.num("signal", s);
                }
                o.boolean("deadline", e.deadline).done()
            }
        };
        if p.len() > max_payload(self.type_byte()) {
            return Err(WireError::TooLarge(p.len()));
        }
        Ok(p.into_bytes())
    }

    /// The whole frame, header and payload.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let p = self.payload()?;
        let mut v = Vec::with_capacity(HEADER_LEN + p.len());
        v.push(self.type_byte());
        v.extend_from_slice(&(p.len() as u32).to_be_bytes());
        v.extend_from_slice(&p);
        Ok(v)
    }

    /// Reads a payload as the frame of type `ty`.
    pub fn decode(ty: u8, payload: &[u8]) -> Result<Frame, WireError> {
        if payload.len() > max_payload(ty) {
            return Err(WireError::TooLarge(payload.len()));
        }
        if ty == T_OUT {
            let (first, rest) = match payload.split_first() {
                Some(x) => x,
                None => return bad("out: no stream byte"),
            };
            let stream = match first {
                1 => Stream::Output,
                2 => Stream::Errors,
                n => return bad(format!("out: stream {n}")),
            };
            return Ok(Frame::Out {
                stream,
                data: rest.to_vec(),
            });
        }
        if !(T_HELLO..=T_ENDED).contains(&ty) {
            return Err(WireError::UnknownType(ty));
        }
        let text = std::str::from_utf8(payload).or_else(|_| bad("not UTF-8"))?;
        let j = parse_json(text)?;
        let o = j.object()?;
        Ok(match ty {
            T_HELLO => Frame::Hello {
                version: o.u32("version")?,
                pid: o.u32("pid")?,
            },
            T_ENV => {
                let mut entries = Vec::new();
                for item in o.get("entries")?.array()? {
                    let e = item.object()?;
                    let value = b64_decode(e.string("value")?)
                        .ok_or_else(|| WireError::Malformed("env: value is not base64".into()))?;
                    entries.push(EnvEntry {
                        name: e.string("name")?.to_owned(),
                        value,
                    });
                }
                Frame::Env { entries }
            }
            T_STARTED => Frame::Started { pid: o.u32("pid")? },
            T_EXEC_FAILED => Frame::ExecFailed {
                errno: o.string("errno")?.to_owned(),
                command: o.string("command")?.to_owned(),
            },
            T_STOP => Frame::Stop {
                grace_ms: o.u64("grace_ms")?,
            },
            T_STOP_RESULT => {
                let mut refused = Vec::new();
                if let Some(list) = o.opt("refused") {
                    for item in list.array()? {
                        let r = item.object()?;
                        refused.push(Refused {
                            signal: r.string("signal")?.to_owned(),
                            errno: r.string("errno")?.to_owned(),
                        });
                    }
                }
                Frame::StopResult(StopResult {
                    term_sent: o.boolean("term_sent")?,
                    kill_sent: o.boolean("kill_sent")?,
                    ended: o.boolean("ended")?,
                    refused,
                })
            }
            T_SIGNAL_REFUSED => Frame::SignalRefused(SignalRefused {
                signal: o.string("signal")?.to_owned(),
                target: o.string("target")?.to_owned(),
                errno: o.string("errno")?.to_owned(),
            }),
            T_ENDED => {
                let code = o.opt("code").map(|v| v.as_int32()).transpose()?;
                let signal = o.opt("signal").map(|v| v.as_int32()).transpose()?;
                if code.is_none() && signal.is_none() {
                    return bad("ended: neither code nor signal");
                }
                let deadline = match o.opt("deadline") {
                    Some(v) => v.as_bool()?,
                    None => false,
                };
                Frame::Ended(Ended {
                    code,
                    signal,
                    deadline,
                })
            }
            other => return Err(WireError::UnknownType(other)),
        })
    }
}

/// Writes one frame (a single `write_all`, so that two writers sharing a
/// lock never interleave) and flushes.
pub fn write_frame<W: Write>(w: &mut W, frame: &Frame) -> Result<(), WireError> {
    let bytes = frame.encode()?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}

/// Reads one frame. `Ok(None)` is the stream ending cleanly between
/// frames; an end inside a frame is [`WireError::Truncated`].
pub fn read_frame<R: Read>(r: &mut R) -> Result<Option<Frame>, WireError> {
    let mut h = [0u8; HEADER_LEN];
    let mut got = 0;
    while got < HEADER_LEN {
        match r.read(&mut h[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(WireError::Truncated),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    let (ty, len) = parse_header(&h)?;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Frame::decode(ty, &payload).map(Some)
}

// ---- JSON, written ------------------------------------------------------

struct Obj(String, bool);

impl Obj {
    fn new() -> Obj {
        Obj(String::from("{"), false)
    }
    fn key(mut self, k: &str) -> Obj {
        if self.1 {
            self.0.push(',');
        }
        self.1 = true;
        put_str(&mut self.0, k);
        self.0.push(':');
        self
    }
    fn num(self, k: &str, n: impl fmt::Display) -> Obj {
        let mut o = self.key(k);
        o.0.push_str(&n.to_string());
        o
    }
    fn boolean(self, k: &str, b: bool) -> Obj {
        let mut o = self.key(k);
        o.0.push_str(if b { "true" } else { "false" });
        o
    }
    fn str(self, k: &str, v: &str) -> Obj {
        let mut o = self.key(k);
        put_str(&mut o.0, v);
        o
    }
    fn done(mut self) -> String {
        self.0.push('}');
        self.0
    }
}

fn put_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

// ---- JSON, read ---------------------------------------------------------

/// Objects nested deeper than this are refused.
const MAX_DEPTH: usize = 8;

#[derive(Debug)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn object(&self) -> Result<&Json, WireError> {
        match self {
            Json::Obj(_) => Ok(self),
            _ => bad("an object was expected"),
        }
    }
    fn array(&self) -> Result<&[Json], WireError> {
        match self {
            Json::Arr(a) => Ok(a),
            _ => bad("an array was expected"),
        }
    }
    fn as_bool(&self) -> Result<bool, WireError> {
        match self {
            Json::Bool(b) => Ok(*b),
            _ => bad("a boolean was expected"),
        }
    }
    fn as_int(&self) -> Result<i64, WireError> {
        match self {
            Json::Int(n) => Ok(*n),
            _ => bad("an integer was expected"),
        }
    }
    fn as_int32(&self) -> Result<i32, WireError> {
        i32::try_from(self.as_int()?).or_else(|_| bad("an integer is out of range"))
    }
    // The object accessors; `self` is an object.
    fn opt(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v)
                .filter(|v| !matches!(v, Json::Null)),
            _ => None,
        }
    }
    fn get(&self, k: &str) -> Result<&Json, WireError> {
        self.opt(k)
            .ok_or_else(|| WireError::Malformed(format!("missing field `{k}`")))
    }
    fn string(&self, k: &str) -> Result<&str, WireError> {
        match self.get(k)? {
            Json::Str(s) => Ok(s),
            _ => bad(format!("field `{k}` is not a string")),
        }
    }
    fn boolean(&self, k: &str) -> Result<bool, WireError> {
        self.get(k)?
            .as_bool()
            .or_else(|_| bad(format!("field `{k}` is not a boolean")))
    }
    fn u64(&self, k: &str) -> Result<u64, WireError> {
        let n = self
            .get(k)?
            .as_int()
            .or_else(|_| bad(format!("field `{k}` is not an integer")))?;
        u64::try_from(n).or_else(|_| bad(format!("field `{k}` is negative")))
    }
    fn u32(&self, k: &str) -> Result<u32, WireError> {
        u32::try_from(self.u64(k)?).or_else(|_| bad(format!("field `{k}` is out of range")))
    }
}

fn parse_json(s: &str) -> Result<Json, WireError> {
    let mut p = Parser {
        b: s.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return bad("trailing bytes after the JSON value");
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> Result<(), WireError> {
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            Ok(())
        } else {
            bad(format!("JSON: `{}` expected at {}", c as char, self.i))
        }
    }
    fn word(&mut self, w: &str, v: Json) -> Result<Json, WireError> {
        if self.b[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Ok(v)
        } else {
            bad(format!("JSON: bad token at {}", self.i))
        }
    }
    fn value(&mut self, depth: usize) -> Result<Json, WireError> {
        if depth > MAX_DEPTH {
            return bad("JSON: nested too deep");
        }
        match self.b.get(self.i) {
            Some(b'{') => {
                self.i += 1;
                let mut m = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(Json::Obj(m));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.ws();
                    self.eat(b':')?;
                    self.ws();
                    let v = self.value(depth + 1)?;
                    m.push((k, v));
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Json::Obj(m));
                        }
                        _ => return bad(format!("JSON: `,` or `}}` expected at {}", self.i)),
                    }
                }
            }
            Some(b'[') => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(Json::Arr(a));
                }
                loop {
                    self.ws();
                    a.push(self.value(depth + 1)?);
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Json::Arr(a));
                        }
                        _ => return bad(format!("JSON: `,` or `]` expected at {}", self.i)),
                    }
                }
            }
            Some(b'"') => Ok(Json::Str(self.string()?)),
            Some(b't') => self.word("true", Json::Bool(true)),
            Some(b'f') => self.word("false", Json::Bool(false)),
            Some(b'n') => self.word("null", Json::Null),
            Some(b'-' | b'0'..=b'9') => self.int(),
            _ => bad(format!("JSON: a value expected at {}", self.i)),
        }
    }
    fn int(&mut self) -> Result<Json, WireError> {
        let start = self.i;
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        let digits = self.i;
        while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        if self.i == digits || (self.b[digits] == b'0' && self.i - digits > 1) {
            return bad("JSON: bad number");
        }
        if matches!(self.b.get(self.i), Some(b'.' | b'e' | b'E')) {
            return bad("JSON: only integers are used");
        }
        let t = std::str::from_utf8(&self.b[start..self.i]).unwrap_or("");
        t.parse::<i64>()
            .map(Json::Int)
            .or_else(|_| bad("JSON: number out of range"))
    }
    fn hex4(&mut self) -> Result<u32, WireError> {
        let h = self
            .b
            .get(self.i..self.i + 4)
            .ok_or_else(|| WireError::Malformed("JSON: short \\u".into()))?;
        let mut n = 0u32;
        for &c in h {
            let d = (c as char)
                .to_digit(16)
                .ok_or_else(|| WireError::Malformed("JSON: bad \\u".into()))?;
            n = n * 16 + d;
        }
        self.i += 4;
        Ok(n)
    }
    fn string(&mut self) -> Result<String, WireError> {
        self.eat(b'"')?;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let c = *self
                .b
                .get(self.i)
                .ok_or_else(|| WireError::Malformed("JSON: unterminated string".into()))?;
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = *self
                        .b
                        .get(self.i)
                        .ok_or_else(|| WireError::Malformed("JSON: bad escape".into()))?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                if self.b.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return bad("JSON: lone surrogate");
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return bad("JSON: lone surrogate");
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            char::from_u32(cp).ok_or_else(|| {
                                WireError::Malformed("JSON: lone surrogate".into())
                            })?
                        }
                        _ => return bad("JSON: bad escape"),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                c if c < 0x20 => return bad("JSON: control character in a string"),
                c => out.push(c),
            }
        }
        String::from_utf8(out).or_else(|_| bad("not UTF-8"))
    }
}

// ---- base64 (standard alphabet, padded) ---------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 of `data`, standard alphabet, with padding.
pub fn b64_encode(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

/// The bytes of a base64 text (standard alphabet, padded), or `None` when
/// it is not one.
pub fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let b = text.as_bytes();
    if !b.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| B64.iter().position(|&x| x == c).map(|p| p as u32);
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    let chunks = b.len() / 4;
    for (i, q) in b.chunks(4).enumerate() {
        let last = i + 1 == chunks;
        let pad = q.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (k, &c) in q.iter().enumerate() {
            let v = if k >= 4 - pad { 0 } else { val(c)? };
            n = n << 6 | v;
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The environment that is handed over prints its names and no value, as
    /// text or as bytes.
    #[test]
    fn an_environment_prints_no_value() {
        let value = b"opened-secret".to_vec();
        let bytes = format!("{value:?}");
        let frame = Frame::Env {
            entries: vec![EnvEntry {
                name: "DB_URL".to_owned(),
                value,
            }],
        };
        let text = format!("{frame:?}");
        assert!(text.contains("DB_URL"), "{text}");
        assert!(
            !text.contains("opened-") && !text.contains(&bytes),
            "{text}"
        );
    }

    fn all() -> Vec<Frame> {
        vec![
            Frame::Hello {
                version: VERSION,
                pid: 1,
            },
            Frame::Env {
                entries: vec![
                    EnvEntry {
                        name: "A".into(),
                        value: b"1".to_vec(),
                    },
                    EnvEntry {
                        name: "B_\"q\"".into(),
                        value: vec![0, 255, 10, 13, 128],
                    },
                    EnvEntry {
                        name: "EMPTY".into(),
                        value: vec![],
                    },
                ],
            },
            Frame::Started { pid: 42 },
            Frame::Out {
                stream: Stream::Output,
                data: b"hello\n".to_vec(),
            },
            Frame::Out {
                stream: Stream::Errors,
                data: vec![0, 1, 2, 255],
            },
            Frame::ExecFailed {
                errno: "ENOEXEC".into(),
                command: "/app/run \"x\" \u{e9}\u{1F600}".into(),
            },
            Frame::Stop { grace_ms: 10_000 },
            Frame::StopResult(StopResult::default()),
            Frame::StopResult(StopResult {
                term_sent: true,
                kill_sent: true,
                ended: false,
                refused: vec![Refused {
                    signal: "TERM".into(),
                    errno: "EPERM".into(),
                }],
            }),
            Frame::SignalRefused(SignalRefused {
                signal: "KILL".into(),
                target: "group".into(),
                errno: "EPERM".into(),
            }),
            Frame::Ended(Ended {
                code: Some(0),
                signal: None,
                deadline: false,
            }),
            Frame::Ended(Ended {
                code: None,
                signal: Some(9),
                deadline: true,
            }),
        ]
    }

    #[test]
    fn every_frame_round_trips() {
        for f in all() {
            let bytes = f.encode().unwrap();
            assert_eq!(bytes[0], f.type_byte());
            let mut c = Cursor::new(bytes);
            assert_eq!(read_frame(&mut c).unwrap(), Some(f.clone()), "{f:?}");
            assert_eq!(read_frame(&mut c).unwrap(), None);
        }
    }

    #[test]
    fn frames_follow_each_other_on_one_stream() {
        let mut buf = Vec::new();
        for f in all() {
            write_frame(&mut buf, &f).unwrap();
        }
        let mut c = Cursor::new(buf);
        for f in all() {
            assert_eq!(read_frame(&mut c).unwrap(), Some(f));
        }
        assert_eq!(read_frame(&mut c).unwrap(), None);
    }

    #[test]
    fn the_header_is_type_then_big_endian_length() {
        let b = Frame::Stop { grace_ms: 5 }.encode().unwrap();
        assert_eq!(b[0], 6);
        let len = u32::from_be_bytes([b[1], b[2], b[3], b[4]]) as usize;
        assert_eq!(len, b.len() - 5);
        assert_eq!(&b[5..], br#"{"grace_ms":5}"#);
    }

    #[test]
    fn out_is_a_stream_byte_and_raw_bytes() {
        let b = Frame::Out {
            stream: Stream::Errors,
            data: b"xy".to_vec(),
        }
        .encode()
        .unwrap();
        assert_eq!(b, [4, 0, 0, 0, 3, 2, b'x', b'y']);
    }

    #[test]
    fn an_oversize_payload_is_refused_both_ways() {
        // Writing.
        let big = Frame::Out {
            stream: Stream::Output,
            data: vec![0; MAX_PAYLOAD],
        };
        assert!(matches!(big.encode(), Err(WireError::TooLarge(_))));
        let fits = Frame::Out {
            stream: Stream::Output,
            data: vec![0; MAX_PAYLOAD - 1],
        };
        assert_eq!(fits.encode().unwrap().len(), HEADER_LEN + MAX_PAYLOAD);
        let env = Frame::Env {
            entries: vec![EnvEntry {
                name: "A".into(),
                value: vec![7; MAX_ENV_PAYLOAD],
            }],
        };
        assert!(matches!(env.encode(), Err(WireError::TooLarge(_))));
        // An environment of 1 MiB of raw values fits its frame.
        let env = Frame::Env {
            entries: vec![EnvEntry {
                name: "A".into(),
                value: vec![7; 1024 * 1024],
            }],
        };
        let b = env.encode().unwrap();
        assert_eq!(read_frame(&mut Cursor::new(b)).unwrap(), Some(env));
        let mut h = vec![T_ENV];
        h.extend_from_slice(&((MAX_ENV_PAYLOAD as u32) + 1).to_be_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(h)),
            Err(WireError::TooLarge(_))
        ));
        // Reading: the length is judged before any payload is read.
        let mut h = vec![T_OUT];
        h.extend_from_slice(&((MAX_PAYLOAD as u32) + 1).to_be_bytes());
        let mut c = Cursor::new(h);
        assert!(matches!(read_frame(&mut c), Err(WireError::TooLarge(n)) if n == MAX_PAYLOAD + 1));
        let mut h = vec![T_OUT];
        h.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(h)),
            Err(WireError::TooLarge(_))
        ));
    }

    #[test]
    fn an_unknown_type_is_refused() {
        for t in [0u8, 10, 99, 255] {
            let mut c = Cursor::new(vec![t, 0, 0, 0, 0]);
            assert!(matches!(read_frame(&mut c), Err(WireError::UnknownType(x)) if x == t));
        }
        assert!(matches!(
            Frame::decode(0, b"{}"),
            Err(WireError::UnknownType(0))
        ));
    }

    #[test]
    fn a_truncated_frame_is_refused() {
        let full = Frame::Started { pid: 7 }.encode().unwrap();
        for n in 1..full.len() {
            let mut c = Cursor::new(full[..n].to_vec());
            assert!(
                matches!(read_frame(&mut c), Err(WireError::Truncated)),
                "cut at {n}"
            );
        }
        assert!(read_frame(&mut Cursor::new(Vec::new())).unwrap().is_none());
    }

    #[test]
    fn malformed_payloads_are_refused() {
        let cases: &[(u8, &[u8])] = &[
            (T_HELLO, b"{}"),
            (T_HELLO, br#"{"version":"1","pid":1}"#),
            (T_HELLO, br#"{"version":-1,"pid":1}"#),
            (T_HELLO, br#"{"version":4294967296,"pid":1}"#),
            (T_HELLO, br#"{"version":1.5,"pid":1}"#),
            (T_HELLO, b"[]"),
            (T_HELLO, br#"{"version":1,"pid":1} x"#),
            (T_HELLO, b"\xff\xfe"),
            (T_HELLO, b""),
            (T_STARTED, br#"{"pid":null}"#),
            (T_ENV, br#"{"entries":[{"name":"A","value":"!!!!"}]}"#),
            (T_ENV, br#"{"entries":[{"name":"A","value":"QQ="}]}"#),
            (T_ENV, br#"{"entries":[{"name":"A"}]}"#),
            (T_ENV, br#"{"entries":{}}"#),
            (T_OUT, b""),
            (T_OUT, b"\x03abc"),
            (T_OUT, b"\x00abc"),
            (T_ENDED, br#"{"deadline":true}"#),
            (T_STOP, br#"{"grace_ms":-5}"#),
            (
                T_STOP_RESULT,
                br#"{"term_sent":1,"kill_sent":false,"ended":false}"#,
            ),
            (T_EXEC_FAILED, br#"{"errno":"ENOENT"}"#),
            (T_EXEC_FAILED, br#"{"errno":"ENOENT","command":"\ud800"}"#),
        ];
        for (t, p) in cases {
            assert!(
                matches!(Frame::decode(*t, p), Err(WireError::Malformed(_))),
                "type {t}: {:?}",
                String::from_utf8_lossy(p)
            );
        }
        // Nesting past the limit.
        let deep = format!("{}{}", "[".repeat(100), "]".repeat(100));
        assert!(Frame::decode(T_HELLO, deep.as_bytes()).is_err());
    }

    #[test]
    fn unknown_fields_and_escapes_are_read() {
        let f = Frame::decode(T_EXEC_FAILED, br#" { "extra": [1,{"a":null}], "errno":"ENOENT", "command":"a\u00e9\ud83d\ude00\n\/" } "#).unwrap();
        assert_eq!(
            f,
            Frame::ExecFailed {
                errno: "ENOENT".into(),
                command: "a\u{e9}\u{1F600}\n/".into()
            }
        );
        let f = Frame::decode(
            T_STOP_RESULT,
            br#"{"term_sent":true,"kill_sent":false,"ended":true}"#,
        )
        .unwrap();
        assert_eq!(
            f,
            Frame::StopResult(StopResult {
                term_sent: true,
                kill_sent: false,
                ended: true,
                refused: vec![]
            })
        );
    }

    #[test]
    fn base64_matches_the_standard_vectors() {
        for (raw, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64_encode(raw.as_bytes()), enc);
            assert_eq!(b64_decode(enc).unwrap(), raw.as_bytes());
        }
        assert!(b64_decode("Zg=").is_none());
        assert!(b64_decode("Z===").is_none());
        assert!(b64_decode("Zg==Zg==").is_none());
        assert!(b64_decode("Zm9\u{e9}").is_none());
    }

    #[test]
    fn a_failing_reader_is_an_io_error() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::ConnectionReset))
            }
        }
        assert!(matches!(read_frame(&mut Broken), Err(WireError::Io(_))));
    }
}
