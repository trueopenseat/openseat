//! Serving a job's published output: files, with no instance.
//!
//! The caller has resolved the space and checked access before anything
//! here runs, also before a `304`. This module turns the request path
//! into a file of the output tree, or refuses it.
//!
//! Output is publisher content and its file names are whatever a run
//! wrote. Three things keep a request inside the tree:
//!
//! 1.  [`normalise`] refuses a path with a dot segment, an encoded
//!     separator, or anything that does not decode to plain names, before
//!     the file system is asked anything.
//! 2.  The file is opened one name at a time from the open output
//!     directory, by the rules of `openseat_shim::beneath`: no link is
//!     followed, no other mount is entered and the tree is not left,
//!     whatever the names are. `openat2`, which has flags for the same, is
//!     not used: systemd answers it with ENOSYS in the Hub's own unit
//!     (`RestrictSUIDSGID=yes`).
//! 3.  Only a regular file is served; its size is that of the open file.
//!
//! The hand-over check has made sure the tree holds no links to begin
//! with. Nothing here relies on that.

use crate::forward::{BoxError, ProxyBody};
use crate::pages;
use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, HeaderMap,
    HeaderValue, IF_NONE_MATCH, LOCATION, X_CONTENT_TYPE_OPTIONS,
};
use http::{Method, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use openseat_shim::beneath::{self, Held, OpenError};
use openseat_types::ports::OutputDir;
use openseat_types::shared::files;
use rustix::fs::{FileType, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::future::Future;
use std::os::fd::AsFd;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

/// The file a directory below the top serves when it has no file of the
/// output's own index name.
const DEFAULT_INDEX: &str = "index.html";

/// The longest path served, in segments. An output is at most this deep.
const MAX_SEGMENTS: usize = 128;

const CHUNK: usize = 64 * 1024;

/// A request path as names inside the output tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreePath {
    /// The names from the top down. Each is one plain component.
    pub segments: Vec<String>,
    /// The path ended with `/`: it asks for a directory.
    pub directory: bool,
}

/// Why a path is not served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathRefusal {
    /// The path is not one a browser sends for a file of the tree: a dot
    /// segment, an encoded separator, a broken escape. `400`.
    Malformed,
    /// The path is well formed and names nothing an output can hold.
    /// `404`.
    NotFound,
}

/// Turns the path of a request, as it was sent, into names inside the
/// tree. `path` is the path inside the space and still percent-encoded.
///
/// Refused as malformed: a path that does not start with `/`; a segment
/// that is `.` or `..`, written plainly or with escapes; an escape that
/// decodes to `/`, `\` or a NUL byte; an escape that is not two
/// hexadecimal digits; a backslash; bytes that are not UTF-8 once
/// decoded. Nothing is "resolved": a path with `..` is never served, also
/// when it would stay inside the tree.
pub fn normalise(path: &str) -> Result<TreePath, PathRefusal> {
    let Some(rest) = path.strip_prefix('/') else {
        return Err(PathRefusal::Malformed);
    };
    let mut segments = Vec::new();
    if rest.is_empty() {
        return Ok(TreePath {
            segments,
            directory: true,
        });
    }
    let directory = rest.ends_with('/');
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    for raw in rest.split('/') {
        let name = decode(raw)?;
        if name == "." || name == ".." {
            return Err(PathRefusal::Malformed);
        }
        if name.is_empty() || name.chars().any(char::is_control) {
            // `a//b`, or a name no hand-over would have let through.
            return Err(PathRefusal::NotFound);
        }
        segments.push(name);
        if segments.len() > MAX_SEGMENTS {
            return Err(PathRefusal::NotFound);
        }
    }
    Ok(TreePath {
        segments,
        directory,
    })
}

/// Decodes one segment.
fn decode(raw: &str) -> Result<String, PathRefusal> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        let decoded = if byte == b'%' {
            let high = bytes.get(at + 1).copied().and_then(hex);
            let low = bytes.get(at + 2).copied().and_then(hex);
            let (Some(high), Some(low)) = (high, low) else {
                return Err(PathRefusal::Malformed);
            };
            at += 3;
            high << 4 | low
        } else {
            at += 1;
            byte
        };
        if matches!(decoded, b'/' | b'\\' | 0) {
            return Err(PathRefusal::Malformed);
        }
        out.push(decoded);
    }
    String::from_utf8(out).map_err(|_| PathRefusal::Malformed)
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The content type of a file, from its extension alone. What is not in
/// the list is `application/octet-stream`: with `nosniff` a browser then
/// offers it for download and does not guess.
pub fn content_type(name: &str) -> &'static str {
    let extension = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => extension.to_ascii_lowercase(),
        _ => String::new(),
    };
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" | "ipynb" => "application/json",
        "txt" | "log" | "md" | "qmd" | "rmd" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "tsv" => "text/tab-separated-values; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "epub" => "application/epub+zip",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "parquet" => "application/vnd.apache.parquet",
        _ => "application/octet-stream",
    }
}

/// The `ETag` of a file of an output. Files of an output never change, so
/// the output's generation and the file's place and size say it all. The
/// generation itself is not shown.
fn etag(generation: &str, segments: &[String], size: u64) -> String {
    let mut hash = Sha256::new();
    hash.update(generation.as_bytes());
    for segment in segments {
        hash.update([0]);
        hash.update(segment.as_bytes());
    }
    hash.update([0]);
    hash.update(size.to_be_bytes());
    let digest = hash.finalize();
    let mut text = String::with_capacity(34);
    text.push('"');
    for byte in &digest[..16] {
        text.push_str(&format!("{byte:02x}"));
    }
    text.push('"');
    text
}

/// Whether `If-None-Match` names this tag. The comparison is the weak
/// one, as the header asks for.
fn matches_etag(headers: &HeaderMap, tag: &str) -> bool {
    headers.get_all(IF_NONE_MATCH).iter().any(|value| {
        value.to_str().is_ok_and(|text| {
            text.split(',').map(str::trim).any(|candidate| {
                candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == tag
            })
        })
    })
}

/// An open file of the tree.
struct Found {
    file: std::fs::File,
    size: u64,
    /// The names of the file from the top, the index name included.
    segments: Vec<String>,
}

enum Lookup {
    File(Found),
    /// The path names a directory and does not end with `/`.
    DirectoryWithoutSlash,
    NotFound,
    /// The tree itself cannot be read: the Hub's fault, not the path's.
    Failed(String),
}

/// What a request gets for an entry that was not opened: what is in the
/// tree and is not served is `NotFound`; that the system said no is never
/// that, so that the Hub's log says why.
fn not_opened(error: OpenError) -> Lookup {
    match error {
        OpenError::System { .. } => {
            Lookup::Failed(format!("cannot open a file of the output: {error}"))
        }
        _ => Lookup::NotFound,
    }
}

/// The held file, open for reading. `segments` are its names.
fn found(held: &Held, segments: Vec<String>) -> Lookup {
    let opened = match held.open(FileType::RegularFile) {
        Ok(opened) => opened,
        Err(e) => return not_opened(e),
    };
    match rustix::fs::fstat(&opened) {
        Ok(stat) => Lookup::File(Found {
            file: opened.into(),
            size: u64::try_from(stat.st_size).unwrap_or(0),
            segments,
        }),
        Err(e) => Lookup::Failed(format!("cannot read a file of the output: {e}")),
    }
}

/// Finds the file a path names: a few opens beneath one directory and a
/// look at what was opened. It is the work of one guarded call
/// ([`serve`]); it is not called any other way.
fn lookup(top: &Path, index_file: &str, path: &TreePath) -> Lookup {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let top = match rustix::fs::open(top, flags, Mode::empty()) {
        Ok(top) => top,
        Err(e) => return Lookup::Failed(format!("cannot open the output: {e}")),
    };
    let mut segments = path.segments.clone();
    let last = if path.directory { None } else { segments.pop() };
    // One component at a time, each beneath the one before: no name can
    // lead out, and no link is followed. In what is no directory, nothing
    // is found.
    let mut below: Option<Held> = None;
    for name in &segments {
        let dir = below.as_ref().map_or(top.as_fd(), AsFd::as_fd);
        below = match beneath::hold(dir, OsStr::new(name)) {
            Ok(next) => Some(next),
            Err(e) => return not_opened(e),
        };
    }
    let dir = below.as_ref().map_or(top.as_fd(), AsFd::as_fd);
    if let Some(name) = last {
        let held = match beneath::hold(dir, OsStr::new(&name)) {
            Ok(held) => held,
            Err(e) => return not_opened(e),
        };
        if held.kind() == FileType::Directory {
            return Lookup::DirectoryWithoutSlash;
        }
        segments.push(name);
        return found(&held, segments);
    }
    // A directory: the output's index at the top; below it, a file of
    // that name if there is one, else `index.html`.
    let mut names = vec![index_file];
    if !segments.is_empty() && index_file != DEFAULT_INDEX {
        names.push(DEFAULT_INDEX);
    }
    for name in names {
        if normalise_name(name).is_none() {
            continue;
        }
        match beneath::hold(dir, OsStr::new(name)) {
            Ok(held) if held.kind() == FileType::RegularFile => {
                segments.push(name.to_owned());
                return found(&held, segments);
            }
            Ok(_) | Err(OpenError::Absent) => {}
            Err(e) => return not_opened(e),
        }
    }
    Lookup::NotFound
}

/// An index name is one plain component, whoever stored it.
fn normalise_name(name: &str) -> Option<&str> {
    (!name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0']))
        .then_some(name)
}

/// What the proxy answers for a request for a file of an output, when it
/// is not the file itself.
#[derive(Debug)]
pub enum Refusal {
    /// `400`: the path is malformed.
    Malformed,
    /// `404`: the Hub's page for a path that is not in the tree.
    NotFound,
    /// `405`: output is read, with `GET` or `HEAD`.
    MethodNotAllowed,
    /// `500`: the output cannot be read. The text is for the Hub's log.
    Failed(String),
    /// `503`: the data directory does not answer (stage 5, C74). The
    /// output is there; it cannot be read now.
    Stuck,
}

/// What is asked of an output.
pub struct StaticRequest<'a> {
    pub method: &'a Method,
    pub headers: &'a HeaderMap,
    /// The path inside the space, as it was sent.
    pub path: &'a str,
    pub query: Option<&'a str>,
    /// The path prefix of the space, empty at the root of a host.
    pub base: &'a str,
    /// The space is open to everyone: a shared cache may keep the answer,
    /// as long as it asks before it uses it.
    pub public: bool,
}

/// Answers a request for a file of `output`. Access has been checked by
/// the caller. A refusal is turned into the Hub's page, or JSON, by the
/// caller as well.
pub async fn serve(
    output: &OutputDir,
    request: StaticRequest<'_>,
) -> Result<Response<ProxyBody>, Refusal> {
    let head = *request.method == Method::HEAD;
    if !head && *request.method != Method::GET {
        return Err(Refusal::MethodNotAllowed);
    }
    let path = normalise(request.path).map_err(|refusal| match refusal {
        PathRefusal::Malformed => Refusal::Malformed,
        PathRefusal::NotFound => Refusal::NotFound,
    })?;

    let top = output.path.clone();
    let index_file = output.index_file.clone();
    let asked = path.clone();
    // Through the guarded threads (C74): a data directory that does not
    // answer makes this a `503` within the limit of one call, and holds
    // no thread that serves requests.
    let found = files::call(move || Ok(lookup(&top, &index_file, &asked)))
        .await
        .map_err(|e| {
            if files::is_stuck(&e) {
                Refusal::Stuck
            } else {
                Refusal::Failed(format!("the lookup of a file broke off: {e}"))
            }
        })?;
    let found = match found {
        Lookup::File(found) => found,
        Lookup::NotFound => return Err(Refusal::NotFound),
        Lookup::Failed(why) => return Err(Refusal::Failed(why)),
        Lookup::DirectoryWithoutSlash => {
            // Relative links of the directory's page need the slash. The
            // path is sent back as it came, which was shown to be made
            // of plain names.
            let mut target = format!("{}{}/", request.base, request.path);
            if let Some(query) = request.query {
                target.push('?');
                target.push_str(query);
            }
            let location = HeaderValue::from_str(&target).map_err(|_| Refusal::NotFound)?;
            let mut response = Response::new(pages::empty_body());
            *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            response.headers_mut().insert(LOCATION, location);
            cache_headers(response.headers_mut(), request.public);
            return Ok(response);
        }
    };

    let tag = etag(&output.generation, &found.segments, found.size);
    let name = found.segments.last().map_or("", String::as_str);
    let mut response = if matches_etag(request.headers, &tag) {
        let mut response = Response::new(pages::empty_body());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
    } else {
        let mut response = if head {
            Response::new(pages::empty_body())
        } else {
            Response::new(
                FileBody {
                    file: files::Handle::new(found.file),
                    at: 0,
                    left: found.size,
                    reading: None,
                }
                .boxed_unsync(),
            )
        };
        let headers = response.headers_mut();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type(name)));
        headers.insert(CONTENT_LENGTH, HeaderValue::from(found.size));
        headers.insert(ACCEPT_RANGES, HeaderValue::from_static("none"));
        response
    };
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&tag) {
        headers.insert(ETAG, value);
    }
    cache_headers(headers, request.public);
    Ok(response)
}

/// The headers every answer about an output carries.
pub fn cache_headers(headers: &mut HeaderMap, public: bool) {
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(if public {
            "no-cache"
        } else {
            "private, no-cache"
        }),
    );
}

/// The `Allow` header of a `405`.
pub fn allow(headers: &mut HeaderMap) {
    headers.insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
}

/// A file as a response body: exactly the size it had when it was
/// opened. Files of an output do not change; if one is shorter than it
/// was, the body ends with an error and the client sees a broken
/// response, not a short one that looks whole.
///
/// Each read of a part is one guarded call (C74). A read that the data
/// directory does not answer in time ends the body with an error: the
/// response breaks off, and no task waits on the directory.
struct FileBody {
    file: files::Handle,
    /// Where the next read begins.
    at: u64,
    left: u64,
    /// The read that is under way.
    reading: Option<Reading>,
}

type Reading = Pin<Box<dyn Future<Output = std::io::Result<Vec<u8>>> + Send>>;

impl Body for FileBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        if self.reading.is_none() {
            let want = usize::try_from(self.left).map_or(CHUNK, |left| left.min(CHUNK));
            let (file, at) = (self.file.clone(), self.at);
            self.reading = Some(Box::pin(async move { file.read_at(at, want).await }));
        }
        let Some(reading) = self.reading.as_mut() else {
            return Poll::Pending;
        };
        let read = match reading.as_mut().poll(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(read) => read,
        };
        self.reading = None;
        match read {
            Err(e) => {
                self.left = 0;
                Poll::Ready(Some(Err(e.into())))
            }
            Ok(chunk) if chunk.is_empty() => {
                self.left = 0;
                Poll::Ready(Some(Err(
                    "a file of the output ended before its size".into()
                )))
            }
            Ok(mut chunk) => {
                let most = usize::try_from(self.left).unwrap_or(usize::MAX);
                chunk.truncate(most);
                self.at += chunk.len() as u64;
                self.left -= chunk.len() as u64;
                Poll::Ready(Some(Ok(Frame::data(Bytes::from(chunk)))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a viewer's request for `path` finds in `top`.
    fn look(top: &Path, path: &str) -> String {
        match lookup(top, "report.html", &normalise(path).unwrap()) {
            Lookup::File(found) => std::io::read_to_string(found.file).unwrap(),
            Lookup::DirectoryWithoutSlash => "a directory".to_owned(),
            Lookup::NotFound => "not found".to_owned(),
            Lookup::Failed(why) => format!("failed: {why}"),
        }
    }

    /// An output of the Hub's user that the Hub may not read is a fault an
    /// operator must see: it is `Failed`, which is logged, not `NotFound`.
    #[test]
    fn what_the_system_refuses_is_not_called_not_found() {
        use rustix::thread::{CapabilitySet, CapabilitySets, set_capabilities};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        std::fs::create_dir(top.join("closed")).unwrap();
        for name in ["report.html", "page.html", "closed/page.html"] {
            std::fs::write(top.join(name), "page").unwrap();
        }
        let closed = || std::fs::Permissions::from_mode(0o000);
        for name in ["report.html", "page.html", "closed"] {
            std::fs::set_permissions(top.join(name), closed()).unwrap();
        }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // Without root's rights over files, as the Hub is.
                let none = CapabilitySets {
                    effective: CapabilitySet::empty(),
                    permitted: CapabilitySet::empty(),
                    inheritable: CapabilitySet::empty(),
                };
                set_capabilities(None, none).unwrap();
                for path in ["/", "/page.html", "/closed/page.html", "/closed/"] {
                    let found = look(top, path);
                    assert!(
                        found.starts_with("failed: ") && found.contains("Permission denied"),
                        "{path}: {found}"
                    );
                }
                assert_eq!(look(top, "/none.html"), "not found");
            });
        });
        std::fs::set_permissions(top.join("closed"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        // A name longer than any file's is the path's fault.
        assert_eq!(look(top, &format!("/{}", "n".repeat(300))), "not found");
        assert!(look(&top.join("gone"), "/").starts_with("failed: "));
    }

    struct Mounted(std::path::PathBuf);

    impl Drop for Mounted {
        fn drop(&mut self) {
            let mut umount = std::process::Command::new("umount");
            let _ = umount.arg("-l").arg(&self.0).status();
        }
    }

    #[test]
    fn a_mount_in_an_output_is_not_served() {
        if !rustix::process::getuid().is_root() {
            eprintln!("skipped: a bind mount needs root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (top, outside) = (dir.path().join("top"), dir.path().join("outside"));
        for dir in [&top.join("sub"), &outside] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("report.html"), "page").unwrap();
        }
        std::fs::write(top.join("report.html"), "page").unwrap();
        for path in ["/", "/report.html", "/sub/", "/sub/report.html"] {
            assert_eq!(look(&top, path), "page", "{path}");
        }
        let mounts = [
            (outside.clone(), top.join("sub")),
            (outside.join("report.html"), top.join("report.html")),
        ];
        let _mounted = mounts.map(|(from, to)| {
            let mut mount = std::process::Command::new("mount");
            let status = mount.arg("--bind").args([&from, &to]).status().unwrap();
            assert!(status.success());
            Mounted(to)
        });
        for path in ["/", "/report.html", "/sub/", "/sub/report.html"] {
            assert_eq!(look(&top, path), "not found", "{path}");
        }
    }

    fn names(path: &str) -> Vec<String> {
        normalise(path).unwrap().segments
    }

    #[test]
    fn plain_paths_become_names() {
        assert_eq!(
            normalise("/"),
            Ok(TreePath {
                segments: vec![],
                directory: true
            })
        );
        assert_eq!(names("/index.html"), ["index.html"]);
        assert_eq!(
            names("/site_libs/quarto/quarto.js"),
            ["site_libs", "quarto", "quarto.js"]
        );
        let dir = normalise("/figures/").unwrap();
        assert!(dir.directory);
        assert_eq!(dir.segments, ["figures"]);
        // Escapes of ordinary characters are decoded.
        assert_eq!(names("/my%20report.html"), ["my report.html"]);
        assert_eq!(names("/%C3%A9t%c3%a9.html"), ["été.html"]);
        // Dots inside a name are a name.
        assert_eq!(names("/a..b/...x/.hidden"), ["a..b", "...x", ".hidden"]);
        assert_eq!(names("/..."), ["..."]);
    }

    #[test]
    fn paths_that_could_leave_the_tree_are_malformed() {
        for path in [
            "",
            "index.html",
            "/..",
            "/../",
            "/../../etc/passwd",
            "/a/../b",
            "/a/..",
            "/.",
            "/./index.html",
            "/a/./b",
            // The same with escapes, in either case and half-escaped.
            "/%2e%2e/%2e%2e/etc/passwd",
            "/%2E%2E/etc/passwd",
            "/.%2e/etc/passwd",
            "/%2e./etc/passwd",
            "/%2e/index.html",
            "/a/%2e%2e/b",
            // Encoded separators.
            "/a%2fb",
            "/a%2Fb",
            "/..%2f..%2fetc%2fpasswd",
            "/a%5cb",
            "/a%5Cb",
            "/..%5c..%5cetc",
            // A NUL byte.
            "/a%00.html",
            "/%00",
            // Broken escapes.
            "/a%",
            "/a%2",
            "/a%zz",
            "/%%32e",
            // A backslash, plain.
            "/a\\b",
            "/..\\..\\etc",
            // Not UTF-8.
            "/%ff%fe",
            "/%c0%ae%c0%ae/etc/passwd",
        ] {
            assert_eq!(normalise(path), Err(PathRefusal::Malformed), "{path}");
        }
    }

    #[test]
    fn a_double_escape_is_a_name_not_a_separator() {
        // Decoded once and no more: `%252e%252e` is the name `%2e%2e`.
        assert_eq!(names("/%252e%252e/x"), ["%2e%2e", "x"]);
        assert_eq!(names("/a%252fb"), ["a%2fb"]);
    }

    #[test]
    fn empty_and_strange_names_are_not_found() {
        for path in ["//", "//etc/passwd", "/a//b", "/a%0ab", "/a%7f", "/%1b"] {
            assert_eq!(normalise(path), Err(PathRefusal::NotFound), "{path}");
        }
        let deep = "/a".repeat(MAX_SEGMENTS + 1);
        assert_eq!(normalise(&deep), Err(PathRefusal::NotFound));
        assert!(normalise(&"/a".repeat(MAX_SEGMENTS)).is_ok());
    }

    #[test]
    fn the_content_type_comes_from_the_extension() {
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
        assert_eq!(content_type("INDEX.HTML"), "text/html; charset=utf-8");
        assert_eq!(content_type("a.b.css"), "text/css; charset=utf-8");
        assert_eq!(content_type("plot.png"), "image/png");
        assert_eq!(content_type("data.csv"), "text/csv; charset=utf-8");
        // No extension, an unknown one, and a name that is only one.
        assert_eq!(content_type("Makefile"), "application/octet-stream");
        assert_eq!(content_type("a.exe"), "application/octet-stream");
        assert_eq!(content_type(".html"), "application/octet-stream");
        assert_eq!(content_type("page.html.bak"), "application/octet-stream");
    }

    #[test]
    fn the_tag_differs_by_output_by_file_and_by_size() {
        let a = etag("g1", &["a".into(), "b".into()], 10);
        assert_eq!(a, etag("g1", &["a".into(), "b".into()], 10));
        assert!(a.starts_with('"') && a.ends_with('"') && a.len() == 34);
        assert!(!a.contains("g1"));
        assert_ne!(a, etag("g2", &["a".into(), "b".into()], 10));
        assert_ne!(a, etag("g1", &["a".into(), "c".into()], 10));
        assert_ne!(a, etag("g1", &["ab".into()], 10));
        assert_ne!(a, etag("g1", &["a".into(), "b".into()], 11));
    }

    #[test]
    fn if_none_match_is_compared_weakly_and_as_a_list() {
        let tag = "\"abc\"";
        let with = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(IF_NONE_MATCH, HeaderValue::from_static(value));
            headers
        };
        assert!(matches_etag(&with("\"abc\""), tag));
        assert!(matches_etag(&with("W/\"abc\""), tag));
        assert!(matches_etag(&with("\"x\", \"abc\""), tag));
        assert!(matches_etag(&with("*"), tag));
        assert!(!matches_etag(&with("\"abd\""), tag));
        assert!(!matches_etag(&with("abc"), tag));
        assert!(!matches_etag(&HeaderMap::new(), tag));
    }
}
