//! A stand-in for the public Hex repository, for tests: a server with TLS
//! on the loopback address, with a certificate authority of its own. It
//! serves `/tarballs/<name>-<version>.tar`, and whatever else a test adds.
//!
//! Tests of other crates take this file with `#[path]`; it uses only
//! `rustls`, `rcgen`, `tar`, `flate2`, `sha2` and `tempfile`.

#![allow(dead_code)]

use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use sha2::Digest;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// The names the certificate is for. All of them are this machine; a test
/// takes one of the others to have a second host.
pub const HOSTS: [&str; 3] = ["localhost", "files.localhost", "denied.localhost"];

/// A package of the repository.
#[derive(Clone)]
pub struct Package {
    pub name: String,
    pub version: String,
    /// Path and text of each file of `contents.tar.gz`.
    pub files: Vec<(String, String)>,
}

impl Package {
    /// A package with no file yet.
    pub fn new(name: &str, version: &str) -> Package {
        Package {
            name: name.to_owned(),
            version: version.to_owned(),
            files: Vec::new(),
        }
    }

    pub fn file(mut self, path: &str, text: &str) -> Package {
        self.files.push((path.to_owned(), text.to_owned()));
        self
    }

    /// The archive, as Hex builds one. The same package gives the same
    /// bytes.
    pub fn archive(&self) -> Vec<u8> {
        let mut contents = tar::Builder::new(Vec::new());
        for (path, text) in &self.files {
            let mut header = header(text.len() as u64, tar::EntryType::Regular);
            contents
                .append_data(&mut header, path, text.as_bytes())
                .unwrap();
        }
        hex_archive(
            &self.name,
            &self.version,
            &gzip(&contents.into_inner().unwrap()),
        )
    }

    /// The outer checksum, the last part of an entry of `mix.lock`.
    pub fn sha256(&self) -> String {
        sha256(&self.archive())
    }
}

pub fn header(size: u64, kind: tar::EntryType) -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_entry_type(kind);
    header
}

pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(bytes).unwrap();
    out.finish().unwrap()
}

/// The outer archive around a `contents.tar.gz`.
pub fn hex_archive(name: &str, version: &str, contents: &[u8]) -> Vec<u8> {
    let metadata =
        format!("{{<<\"name\">>,<<\"{name}\">>}}.\n{{<<\"version\">>,<<\"{version}\">>}}.\n");
    let mut outer = tar::Builder::new(Vec::new());
    for (path, bytes) in [
        ("VERSION", b"3".as_slice()),
        ("CHECKSUM", b"not checked: the outer checksum covers it"),
        ("metadata.config", metadata.as_bytes()),
        ("contents.tar.gz", contents),
    ] {
        let mut header = header(bytes.len() as u64, tar::EntryType::Regular);
        outer.append_data(&mut header, path, bytes).unwrap();
    }
    outer.into_inner().unwrap()
}

pub fn sha256(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What the server answers for a path.
#[derive(Clone)]
enum Answer {
    Bytes(Arc<Vec<u8>>),
    /// `302` to this address.
    Redirect(String),
    Status(u16),
    /// This status, once the other path was asked for.
    StatusAfter(u16, String),
    /// Nothing, for as long as the client waits.
    Stall,
    /// An answer without end, one byte at a time.
    Trickle,
}

#[derive(Default)]
struct Shared {
    answers: Mutex<BTreeMap<String, Answer>>,
    /// Requests still to be broken: each second one is cut off in the
    /// middle, the others are answered with 503.
    broken: Mutex<u32>,
    /// `method path` of each request.
    requests: Mutex<Vec<String>>,
    /// How many clients of a stalled answer went away.
    gone: Mutex<u32>,
    /// The directory of the Git repositories under `/git/`, and whether
    /// they give out a commit by its id.
    git: Mutex<Option<(PathBuf, bool)>>,
}

pub struct Repository {
    port: u16,
    shared: Arc<Shared>,
    dir: tempfile::TempDir,
}

impl Repository {
    /// Serves these packages until the test ends.
    pub fn start(packages: &[Package]) -> Repository {
        let dir = tempfile::tempdir().unwrap();
        let (tls, ca) = tls();
        std::fs::write(dir.path().join("ca.pem"), ca).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared::default());
        let serving = shared.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (tls, shared) = (tls.clone(), serving.clone());
                std::thread::spawn(move || {
                    // A client that goes away is no fault of the server.
                    let _ = serve(stream, tls, &shared);
                });
            }
        });
        let repository = Repository { port, shared, dir };
        for package in packages {
            repository.serve(&tarball(&package.name, &package.version), package.archive());
        }
        repository
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The address for `repositories.hex`.
    pub fn url(&self) -> String {
        self.url_at("localhost")
    }

    /// The same server under another of [`HOSTS`].
    pub fn url_at(&self, host: &str) -> String {
        format!("https://{host}:{}", self.port)
    }

    /// The file for `SSL_CERT_FILE`.
    pub fn ca_file(&self) -> PathBuf {
        self.dir.path().join("ca.pem")
    }

    pub fn serve(&self, path: &str, bytes: Vec<u8>) {
        self.answer(path, Answer::Bytes(Arc::new(bytes)));
    }

    pub fn redirect(&self, path: &str, to: &str) {
        self.answer(path, Answer::Redirect(to.to_owned()));
    }

    pub fn refuse(&self, path: &str, status: u16) {
        self.answer(path, Answer::Status(status));
    }

    /// Refuses `path`, but not before `other` was asked for.
    pub fn refuse_after(&self, path: &str, status: u16, other: &str) {
        self.answer(path, Answer::StatusAfter(status, other.to_owned()));
    }

    pub fn stall(&self, path: &str) {
        self.answer(path, Answer::Stall);
    }

    pub fn trickle(&self, path: &str) {
        self.answer(path, Answer::Trickle);
    }

    /// How many clients of a stalled answer went away.
    pub fn gone(&self) -> u32 {
        *self.shared.gone.lock().unwrap()
    }

    fn answer(&self, path: &str, answer: Answer) {
        self.shared
            .answers
            .lock()
            .unwrap()
            .insert(path.to_owned(), answer);
    }

    /// Breaks the next `count` answers.
    pub fn break_next(&self, count: u32) {
        *self.shared.broken.lock().unwrap() = count;
    }

    /// Serves the bare repositories of `dir` under `/git/`. `by_id`:
    /// whether a commit may be asked for by its id, as large hosts allow.
    pub fn serve_git(&self, dir: &Path, by_id: bool) {
        *self.shared.git.lock().unwrap() = Some((dir.to_owned(), by_id));
    }

    pub fn requests(&self) -> Vec<String> {
        self.shared.requests.lock().unwrap().clone()
    }
}

pub fn tarball(name: &str, version: &str) -> String {
    format!("/tarballs/{name}-{version}.tar")
}

/// The server's settings, and its authority's certificate as text.
fn tls() -> (Arc<ServerConfig>, String) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name
        .push(rcgen::DnType::CommonName, "stand-in authority");
    let ca = ca.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let names: Vec<String> = HOSTS.iter().map(|h| (*h).to_owned()).collect();
    let leaf = CertificateParams::new(names)
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
    (Arc::new(config), ca.pem())
}

/// Answers one request and closes the connection.
fn serve(stream: TcpStream, tls: Arc<ServerConfig>, shared: &Shared) -> std::io::Result<()> {
    let connection = ServerConnection::new(tls).map_err(std::io::Error::other)?;
    let mut stream = StreamOwned::new(connection, stream);
    let (head, body) = read_request(&mut stream)?;
    let mut words = head.split(' ');
    let method = words.next().unwrap_or("").to_owned();
    let target = words.next().unwrap_or("").to_owned();
    shared
        .requests
        .lock()
        .unwrap()
        .push(format!("{method} {target}"));

    let broken = {
        let mut left = shared.broken.lock().unwrap();
        let now = *left;
        *left = now.saturating_sub(1);
        now
    };
    let git = shared.git.lock().unwrap().clone();
    let path = target.split('?').next().unwrap_or("");
    let answer = shared.answers.lock().unwrap().get(path).cloned();
    if broken > 0 && broken.is_multiple_of(2) {
        // Half of what was promised, then the connection ends.
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2000\r\n\r\n")?;
        stream.write_all(&[0; 1000])?;
    } else if broken > 0 {
        plain(&mut stream, "503 Service Unavailable", b"")?;
    } else if let Some(answer) = answer {
        match answer {
            Answer::Bytes(bytes) => plain(&mut stream, "200 OK", &bytes)?,
            Answer::Status(status) => plain(&mut stream, &format!("{status} No"), b"")?,
            Answer::StatusAfter(status, other) => {
                let asked = |line: &String| line.contains(&other);
                while !shared.requests.lock().unwrap().iter().any(asked) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                plain(&mut stream, &format!("{status} No"), b"")?;
            }
            Answer::Stall => {
                // Ends with the client, with or without a farewell.
                let _ = stream.read(&mut [0]);
                *shared.gone.lock().unwrap() += 1;
            }
            Answer::Trickle => {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n")?;
                loop {
                    stream.write_all(b"0")?;
                    stream.flush()?;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            Answer::Redirect(to) => write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
            )?,
        }
    } else if let Some((dir, by_id)) = git
        && path.starts_with("/git/")
    {
        let answer = git_backend(&dir, by_id, &method, &target, &head, &body)?;
        stream.write_all(&answer)?;
    } else {
        plain(&mut stream, "404 Not Found", b"")?;
    }
    stream.conn.send_close_notify();
    stream.flush()
}

fn plain(stream: &mut impl Write, status: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn read_request(stream: &mut impl Read) -> std::io::Result<(String, Vec<u8>)> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let length = field(&head, "content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    Ok((head, body))
}

fn field(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// Git's own server program, as a CGI program. Without the protocol's
/// second version it refuses a commit that no branch names, as an old
/// server does.
fn git_backend(
    dir: &Path,
    by_id: bool,
    method: &str,
    target: &str,
    head: &str,
    body: &[u8],
) -> std::io::Result<Vec<u8>> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut command = Command::new("git");
    command
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", dir)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "safe.directory")
        .env("GIT_CONFIG_VALUE_0", "*")
        .env("PATH_INFO", path.trim_start_matches("/git"))
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", method)
        .env("CONTENT_LENGTH", body.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (name, variable) in [
        ("content-type", "CONTENT_TYPE"),
        ("content-encoding", "HTTP_CONTENT_ENCODING"),
    ] {
        if let Some(value) = field(head, name) {
            command.env(variable, value);
        }
    }
    if by_id && let Some(value) = field(head, "git-protocol") {
        command.env("GIT_PROTOCOL", value);
    }
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().unwrap();
    let sent = body.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(&sent);
    });
    let output = child.wait_with_output()?.stdout;
    let _ = writer.join();
    let split = output
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(output.len());
    let fields = String::from_utf8_lossy(&output[..split]).into_owned();
    let body = output.get(split + 4..).unwrap_or_default();
    let status = field(&fields, "status").unwrap_or_else(|| "200 OK".to_owned());
    let mut answer = format!(
        "HTTP/1.1 {status}\r\n{fields}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(body);
    Ok(answer)
}
