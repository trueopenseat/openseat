//! The framing rejections: the defence against request smuggling.
//!
//! Two parsers that disagree about where a request ends can be made to see
//! different requests in the same bytes. The proxy therefore refuses, with
//! `400`, every request whose length could be read in two ways: one with
//! both `Content-Length` and `Transfer-Encoding`, a repeated or
//! non-numeric `Content-Length`, a `Transfer-Encoding` other than
//! `chunked`, header names or values with control characters, and a header
//! block over 64 KiB.
//!
//! The HTTP library refuses some of these itself. It accepts others after
//! tidying them up (it drops a `Content-Length` beside `Transfer-Encoding`
//! and merges equal lengths), so that the handler can no longer see them.
//! [`Guarded`] therefore reads the bytes of a connection before the
//! library does and notes a violation in a [`FramingWatch`]; the handler
//! asks the watch and answers `400`. [`check_headers`] looks at the parsed
//! request as well, for connections that have no guard.

use http::HeaderMap;
use http::header::{CONTENT_LENGTH, TRANSFER_ENCODING};
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The largest header block that is accepted, request line included.
pub const MAX_HEAD: usize = 64 * 1024;

/// The most header lines the guard looks at; the HTTP library accepts
/// fewer.
const MAX_HEADERS: usize = 128;

/// The longest chunk-size line of a chunked body.
const MAX_CHUNK_LINE: usize = 4096;

/// What was wrong with a request's framing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Violation {
    /// Both `Content-Length` and `Transfer-Encoding`.
    LengthAndEncoding,
    /// More than one `Content-Length`.
    RepeatedLength,
    /// A `Content-Length` that is not a plain number.
    BadLength,
    /// A `Transfer-Encoding` other than `chunked`, or more than one.
    BadEncoding,
    /// A control character in a header name or value.
    ControlCharacter,
    /// A header block over 64 KiB.
    HeadTooLarge,
    /// A request head or chunked body that does not parse.
    Malformed,
}

impl Violation {
    /// One sentence for the person who sent the request.
    pub const fn message(self) -> &'static str {
        match self {
            Violation::LengthAndEncoding => {
                "The request has both Content-Length and Transfer-Encoding. Send only one of them."
            }
            Violation::RepeatedLength => {
                "The request has more than one Content-Length. Send it once."
            }
            Violation::BadLength => "The request's Content-Length is not a number.",
            Violation::BadEncoding => {
                "The request's Transfer-Encoding is not `chunked`. No other encoding is accepted."
            }
            Violation::ControlCharacter => "A header of the request contains a control character.",
            Violation::HeadTooLarge => "The request's headers are larger than 64 KiB.",
            Violation::Malformed => "The request is not valid HTTP/1.1.",
        }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// Checks the headers of a request the HTTP library has parsed. This sees
/// less than [`Guarded`] does, because the library has already dropped
/// some of what was sent.
pub fn check_headers(headers: &HeaderMap) -> Result<(), Violation> {
    let mut lengths = headers.get_all(CONTENT_LENGTH).iter();
    let length = lengths.next();
    if lengths.next().is_some() {
        return Err(Violation::RepeatedLength);
    }
    let mut encodings = headers.get_all(TRANSFER_ENCODING).iter();
    let encoding = encodings.next();
    if encodings.next().is_some() {
        return Err(Violation::BadEncoding);
    }
    if length.is_some() && encoding.is_some() {
        return Err(Violation::LengthAndEncoding);
    }
    if let Some(length) = length {
        check_length(length.as_bytes())?;
    }
    if let Some(encoding) = encoding
        && !is_chunked(encoding.as_bytes())
    {
        return Err(Violation::BadEncoding);
    }
    for value in headers.values() {
        if has_control(value.as_bytes()) {
            return Err(Violation::ControlCharacter);
        }
    }
    Ok(())
}

fn check_length(value: &[u8]) -> Result<u64, Violation> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return Err(Violation::BadLength);
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or(Violation::BadLength)
}

fn is_chunked(value: &[u8]) -> bool {
    value.trim_ascii().eq_ignore_ascii_case(b"chunked")
}

/// A tab is allowed inside a value; no other control character is.
fn has_control(value: &[u8]) -> bool {
    value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

/// Where in the byte stream of a connection the scanner is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// In a request head, which is collected until it is complete.
    Head,
    /// In a body with a known length; so many bytes are left.
    Body(u64),
    /// In the size line of a chunk.
    ChunkSize,
    ChunkData(u64),
    /// The line end after a chunk's data; so many of its bytes are left.
    ChunkEnd(u8),
    /// In the trailer lines after the last chunk.
    Trailers,
    /// A violation was found; nothing more is looked at.
    Broken,
}

/// Follows the requests of one connection and reports the first violation.
#[derive(Debug)]
pub struct Scanner {
    state: State,
    /// The head, or the line, being collected.
    buf: Vec<u8>,
    trailer_bytes: usize,
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner {
    pub fn new() -> Self {
        Self {
            state: State::Head,
            buf: Vec::new(),
            trailer_bytes: 0,
        }
    }

    /// Whether the client is in the middle of a request body: bytes of it
    /// are still to come. After a violation the framing is not known, and
    /// this is `true` as well.
    pub fn in_body(&self) -> bool {
        !matches!(self.state, State::Head)
    }

    /// Takes the next bytes the client sent. Returns the violation, once,
    /// when these bytes complete one.
    pub fn feed(&mut self, mut rest: &[u8]) -> Option<Violation> {
        while !rest.is_empty() {
            match self.step(&mut rest) {
                Ok(()) => {}
                Err(violation) => {
                    self.state = State::Broken;
                    self.buf = Vec::new();
                    return Some(violation);
                }
            }
            if self.state == State::Broken {
                return None;
            }
        }
        None
    }

    fn step(&mut self, rest: &mut &[u8]) -> Result<(), Violation> {
        match self.state {
            State::Broken => *rest = &[],
            State::Head => {
                self.buf.extend_from_slice(rest);
                // A head can only end with a line end, so bytes without
                // one are not worth another parse.
                let parsed = if rest.contains(&b'\n') {
                    head_end(&self.buf)?
                } else {
                    None
                };
                match parsed {
                    None => {
                        if self.buf.len() > MAX_HEAD {
                            return Err(Violation::HeadTooLarge);
                        }
                        *rest = &[];
                    }
                    Some((len, next)) => {
                        // The head ended inside the new bytes; what follows
                        // it belongs to the body or to the next request.
                        let after = self.buf.len() - len;
                        *rest = &rest[rest.len() - after..];
                        self.buf.clear();
                        self.state = next;
                    }
                }
            }
            State::Body(left) => {
                let take = left.min(rest.len() as u64);
                *rest = &rest[take as usize..];
                self.state = match left - take {
                    0 => State::Head,
                    left => State::Body(left),
                };
            }
            State::ChunkSize => {
                if let Some(line) = self.line(rest, MAX_CHUNK_LINE)? {
                    self.state = match chunk_size(&line)? {
                        0 => {
                            self.trailer_bytes = 0;
                            State::Trailers
                        }
                        size => State::ChunkData(size),
                    };
                }
            }
            State::ChunkData(left) => {
                let take = left.min(rest.len() as u64);
                *rest = &rest[take as usize..];
                self.state = match left - take {
                    0 => State::ChunkEnd(2),
                    left => State::ChunkData(left),
                };
            }
            State::ChunkEnd(left) => {
                let want = if left == 2 { b'\r' } else { b'\n' };
                if rest[0] != want {
                    return Err(Violation::Malformed);
                }
                *rest = &rest[1..];
                self.state = if left == 2 {
                    State::ChunkEnd(1)
                } else {
                    State::ChunkSize
                };
            }
            State::Trailers => {
                if let Some(line) = self.line(rest, MAX_HEAD)? {
                    self.trailer_bytes += line.len() + 2;
                    if self.trailer_bytes > MAX_HEAD {
                        return Err(Violation::HeadTooLarge);
                    }
                    if line.is_empty() {
                        self.state = State::Head;
                    } else if has_control(&line) {
                        return Err(Violation::ControlCharacter);
                    }
                }
            }
        }
        Ok(())
    }

    /// Collects bytes up to the end of a line. Returns the line without
    /// its `\r\n` once it is complete.
    fn line(&mut self, rest: &mut &[u8], max: usize) -> Result<Option<Vec<u8>>, Violation> {
        let Some(end) = rest.iter().position(|&b| b == b'\n') else {
            self.buf.extend_from_slice(rest);
            *rest = &[];
            return if self.buf.len() > max {
                Err(Violation::Malformed)
            } else {
                Ok(None)
            };
        };
        self.buf.extend_from_slice(&rest[..end]);
        *rest = &rest[end + 1..];
        let mut line = std::mem::take(&mut self.buf);
        // A line ends with `\r\n`; a bare `\n` is how two parsers come to
        // disagree.
        if line.pop() != Some(b'\r') || line.len() > max {
            return Err(Violation::Malformed);
        }
        Ok(Some(line))
    }
}

/// The size of a chunk from its size line: hexadecimal digits, then
/// optionally `;` and an extension, which is ignored.
fn chunk_size(line: &[u8]) -> Result<u64, Violation> {
    let digits = line
        .iter()
        .position(|b| !b.is_ascii_hexdigit())
        .unwrap_or(line.len());
    let (number, extension) = line.split_at(digits);
    let fine = (1..=16).contains(&digits)
        && (extension.is_empty() || extension[0] == b';')
        && !has_control(extension);
    if !fine {
        return Err(Violation::Malformed);
    }
    std::str::from_utf8(number)
        .ok()
        .and_then(|text| u64::from_str_radix(text, 16).ok())
        .ok_or(Violation::Malformed)
}

/// Looks for a complete request head at the start of `buf`. Returns its
/// length and what follows it, `None` while the head is incomplete, and
/// the violation if the head has one.
fn head_end(buf: &[u8]) -> Result<Option<(usize, State)>, Violation> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    let len = match request.parse(buf) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(_) => return Err(Violation::Malformed),
    };
    if len > MAX_HEAD {
        return Err(Violation::HeadTooLarge);
    }
    let mut length = None;
    let mut lengths = 0;
    let mut encodings = 0;
    let mut chunked = false;
    for header in request.headers.iter() {
        if has_control(header.value) || has_control(header.name.as_bytes()) {
            return Err(Violation::ControlCharacter);
        }
        if header.name.eq_ignore_ascii_case("content-length") {
            lengths += 1;
            length = Some(check_length(header.value)?);
        } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
            encodings += 1;
            chunked = is_chunked(header.value);
        }
    }
    if lengths > 0 && encodings > 0 {
        return Err(Violation::LengthAndEncoding);
    }
    if lengths > 1 {
        return Err(Violation::RepeatedLength);
    }
    if encodings > 1 || (encodings == 1 && !chunked) {
        return Err(Violation::BadEncoding);
    }
    let next = match length {
        _ if chunked => State::ChunkSize,
        Some(0) | None => State::Head,
        Some(length) => State::Body(length),
    };
    Ok(Some((len, next)))
}

#[derive(Debug, Default)]
struct WatchInner {
    violation: Mutex<Option<Violation>>,
    opaque: AtomicBool,
    in_body: AtomicBool,
}

/// What the guard of one connection has seen. The handler gets it with
/// the request, through [`crate::ConnInfo`].
#[derive(Clone, Debug, Default)]
pub struct FramingWatch {
    inner: Arc<WatchInner>,
}

impl FramingWatch {
    /// The violation on this connection, if there was one. After a
    /// violation nothing on the connection can be trusted, so every later
    /// request is refused as well.
    pub fn violation(&self) -> Option<Violation> {
        *self
            .inner
            .violation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Says that the connection no longer carries HTTP: it was upgraded to
    /// a WebSocket. The guard stops reading its bytes.
    pub fn set_opaque(&self) {
        self.inner.opaque.store(true, Ordering::SeqCst);
    }

    /// Whether the connection was upgraded (see [`FramingWatch::set_opaque`]).
    pub fn is_opaque(&self) -> bool {
        self.inner.opaque.load(Ordering::SeqCst)
    }

    /// Whether the bytes read so far end inside a request body: the
    /// client still has some of it to send, or the framing is broken. A
    /// connection closed now leaves bytes unread.
    pub fn in_body(&self) -> bool {
        self.inner.in_body.load(Ordering::SeqCst)
    }

    fn note(&self, violation: Violation) {
        self.inner
            .violation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(violation);
    }
}

/// A client connection whose incoming bytes are checked before the HTTP
/// library sees them. It changes nothing in the stream. For HTTP/1 only.
#[derive(Debug)]
pub struct Guarded<I> {
    io: I,
    scanner: Scanner,
    watch: FramingWatch,
}

impl<I> Guarded<I> {
    /// Wraps a connection. Put the watch into the [`crate::ConnInfo`] of
    /// every request of this connection.
    pub fn new(io: I) -> (Self, FramingWatch) {
        let watch = FramingWatch::default();
        (Self::with_watch(io, watch.clone()), watch)
    }

    /// As [`Guarded::new`], with a watch made before, for a wrapper of
    /// `io` that needs it too.
    pub fn with_watch(io: I, watch: FramingWatch) -> Self {
        Self {
            io,
            scanner: Scanner::new(),
            watch,
        }
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for Guarded<I> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let this = &mut *self;
        let polled = Pin::new(&mut this.io).poll_read(cx, buf);
        if matches!(polled, Poll::Ready(Ok(()))) && !this.watch.inner.opaque.load(Ordering::SeqCst)
        {
            if let Some(violation) = this.scanner.feed(&buf.filled()[before..]) {
                this.watch.note(violation);
            }
            this.watch
                .inner
                .in_body
                .store(this.scanner.in_body(), Ordering::SeqCst);
        }
        polled
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for Guarded<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(bytes: &[u8]) -> Option<Violation> {
        // Whole, and one byte at a time: the answer must not depend on how
        // the bytes arrive.
        let whole = Scanner::new().feed(bytes);
        let mut scanner = Scanner::new();
        let mut trickled = None;
        let step = if bytes.len() < 4096 { 1 } else { 997 };
        for piece in bytes.chunks(step) {
            trickled = trickled.or(scanner.feed(piece));
        }
        assert_eq!(whole, trickled, "{:?}", String::from_utf8_lossy(bytes));
        whole
    }

    #[test]
    fn ordinary_requests_pass() {
        let stream = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n\
            POST /x HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nhello\
            POST /y HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n\
            5\r\nhello\r\na;ext=1\r\n0123456789\r\n0\r\nTrailer: x\r\n\r\n\
            GET /z HTTP/1.1\r\nHost: a\r\nX-Tab: a\tb\r\n\r\n";
        assert_eq!(scan(stream), None);
    }

    #[test]
    fn the_scanner_knows_when_a_body_is_still_to_come() {
        let mut scanner = Scanner::new();
        assert!(!scanner.in_body());
        scanner.feed(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n");
        assert!(!scanner.in_body(), "no body");
        scanner.feed(b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nhel");
        assert!(scanner.in_body(), "two bytes to come");
        scanner.feed(b"lo");
        assert!(!scanner.in_body());
        scanner.feed(b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert!(scanner.in_body(), "a chunked body begins");
        scanner.feed(b"3\r\nabc\r\n0\r\n\r\n");
        assert!(!scanner.in_body());
        scanner.feed(b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n");
        assert!(
            scanner.in_body(),
            "after a violation the framing is not known"
        );
    }

    #[test]
    fn a_body_is_not_read_as_a_request() {
        // The body looks like a smuggling attempt; it is only a body.
        let body = "GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n";
        let stream = format!(
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: {}\r\n\r\n{body}GET / HTTP/1.1\r\n\r\n",
            body.len()
        );
        assert_eq!(scan(stream.as_bytes()), None);
    }

    #[test]
    fn each_ambiguous_head_is_a_violation() {
        let cases: &[(&str, Violation)] = &[
            (
                "Content-Length: 3\r\nTransfer-Encoding: chunked\r\n",
                Violation::LengthAndEncoding,
            ),
            (
                "Transfer-Encoding: chunked\r\nContent-Length: 3\r\n",
                Violation::LengthAndEncoding,
            ),
            (
                "Content-Length: 3\r\nContent-Length: 3\r\n",
                Violation::RepeatedLength,
            ),
            (
                "Content-Length: 3\r\ncontent-length: 4\r\n",
                Violation::RepeatedLength,
            ),
            ("Content-Length: 3, 3\r\n", Violation::BadLength),
            ("Content-Length: +3\r\n", Violation::BadLength),
            ("Content-Length: 0x10\r\n", Violation::BadLength),
            ("Content-Length: \r\n", Violation::BadLength),
            ("Content-Length: -1\r\n", Violation::BadLength),
            (
                "Content-Length: 99999999999999999999999\r\n",
                Violation::BadLength,
            ),
            ("Transfer-Encoding: gzip\r\n", Violation::BadEncoding),
            (
                "Transfer-Encoding: gzip, chunked\r\n",
                Violation::BadEncoding,
            ),
            (
                "Transfer-Encoding: chunked, chunked\r\n",
                Violation::BadEncoding,
            ),
            ("Transfer-Encoding: xchunked\r\n", Violation::BadEncoding),
            (
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
                Violation::BadEncoding,
            ),
            ("Transfer-Encoding: identity\r\n", Violation::BadEncoding),
        ];
        for (headers, expected) in cases {
            let request = format!("POST / HTTP/1.1\r\nHost: a\r\n{headers}\r\nabc");
            assert_eq!(scan(request.as_bytes()), Some(*expected), "{headers:?}");
        }
    }

    #[test]
    fn control_characters_and_folded_lines_are_violations() {
        for headers in [
            "X-A: a\0b\r\n",
            "X-A: a\x01b\r\n",
            "X-A: a\x7fb\r\n",
            "X-A: a\rb\r\n",
            "X\0A: a\r\n",
            "X A: a\r\n",
            "X-A : a\r\n",
            "X-A: a\r\n folded\r\n",
            "X-A: a\r\n\tfolded\r\n",
        ] {
            let request = format!("GET / HTTP/1.1\r\nHost: a\r\n{headers}\r\n");
            assert!(scan(request.as_bytes()).is_some(), "{headers:?}");
        }
    }

    #[test]
    fn a_head_over_64_kib_is_a_violation_whether_or_not_it_ends() {
        let big = "a".repeat(MAX_HEAD);
        let complete = format!("GET / HTTP/1.1\r\nHost: a\r\nX-Big: {big}\r\n\r\n");
        assert_eq!(scan(complete.as_bytes()), Some(Violation::HeadTooLarge));
        let endless = format!("GET / HTTP/1.1\r\nHost: a\r\nX-Big: {big}{big}");
        assert_eq!(
            Scanner::new().feed(endless.as_bytes()),
            Some(Violation::HeadTooLarge)
        );
        // Just under the limit passes.
        let fits = format!(
            "GET / HTTP/1.1\r\nHost: a\r\nX-Big: {}\r\n\r\n",
            "a".repeat(MAX_HEAD - 100)
        );
        assert_eq!(scan(fits.as_bytes()), None);
    }

    #[test]
    fn a_malformed_chunked_body_is_a_violation() {
        for body in [
            "5\nhello\r\n0\r\n\r\n",
            "5\r\nhello\n0\r\n\r\n",
            "5\r\nhelloX\r\n0\r\n\r\n",
            " 5\r\nhello\r\n0\r\n\r\n",
            "5 \r\nhello\r\n0\r\n\r\n",
            "0x5\r\nhello\r\n0\r\n\r\n",
            "\r\n0\r\n\r\n",
            "11111111111111111\r\n",
            "5\r\nhello\r\n0\r\nX: a\x01\r\n\r\n",
            "5\r\nhello\r\n0\r\nX: a\n\r\n",
        ] {
            let request =
                format!("POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n{body}");
            assert!(scan(request.as_bytes()).is_some(), "{body:?}");
        }
    }

    #[test]
    fn a_violation_in_a_later_request_of_the_connection_is_found() {
        let stream = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n\
            POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\nhi\
            POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(scan(stream), Some(Violation::LengthAndEncoding));
    }

    #[test]
    fn the_violation_is_reported_once_and_then_nothing_is_read() {
        let mut scanner = Scanner::new();
        assert!(
            scanner
                .feed(b"GET / HTTP/1.1\r\nContent-Length: x\r\n\r\n")
                .is_some()
        );
        assert_eq!(
            scanner.feed(b"GET / HTTP/1.1\r\nContent-Length: x\r\n\r\n"),
            None
        );
    }

    #[test]
    fn parsed_headers_are_checked_too() {
        fn map(pairs: &[(&str, &str)]) -> HeaderMap {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.append(
                    http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    http::HeaderValue::from_bytes(value.as_bytes()).unwrap(),
                );
            }
            map
        }
        assert_eq!(check_headers(&map(&[("content-length", "3")])), Ok(()));
        assert_eq!(
            check_headers(&map(&[("transfer-encoding", "Chunked")])),
            Ok(())
        );
        assert_eq!(
            check_headers(&map(&[("content-length", "3"), ("content-length", "3")])),
            Err(Violation::RepeatedLength)
        );
        assert_eq!(
            check_headers(&map(&[
                ("content-length", "3"),
                ("transfer-encoding", "chunked")
            ])),
            Err(Violation::LengthAndEncoding)
        );
        assert_eq!(
            check_headers(&map(&[("content-length", "3,3")])),
            Err(Violation::BadLength)
        );
        assert_eq!(
            check_headers(&map(&[("transfer-encoding", "gzip")])),
            Err(Violation::BadEncoding)
        );
    }
}
