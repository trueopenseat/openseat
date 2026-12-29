//! A stand-in for the cluster's API in the tests of the `kubernetes`
//! client: a small HTTP server, with or without TLS, that answers from a
//! script and keeps what it was asked.

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

/// One request as the server read it.
#[derive(Clone, Debug)]
pub struct Asked {
    pub method: String,
    /// The path with its query, as sent.
    pub target: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    /// The connection it came on, counted from 0.
    pub connection: usize,
    /// The client certificate the connection was opened with (DER), if
    /// any.
    pub client_cert: Option<Vec<u8>>,
}

impl Asked {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    /// One value of the query, decoded.
    pub fn query(&self, name: &str) -> Option<String> {
        let query = self.target.split_once('?')?.1;
        query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (k == name).then(|| decode(v))
        })
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What the server does with a request.
#[derive(Clone, Debug)]
pub enum Reply {
    /// A whole answer: the status and a JSON body.
    Json(u16, String),
    /// The same with more header lines, each a name and a value (the
    /// API's `Date`, for the clock of a Hub outside the cluster).
    JsonWith(u16, String, Vec<(String, String)>),
    /// An HTTP 200 whose body is sent line by line and then ended as the
    /// API ends a watch at its time limit.
    Lines(Vec<String>),
    /// The same, but the connection is then held open and silent.
    LinesThenSilence(Vec<String>),
    /// The same, but the connection is then dropped in the middle of the
    /// body, as when the API server stops.
    LinesThenCut(Vec<String>),
    /// The connection is closed with no answer.
    Hangup,
}

type Script = dyn Fn(&Asked, usize) -> Reply + Send + Sync;

/// The running server.
pub struct Api {
    pub addr: SocketAddr,
    asked: Arc<Mutex<Vec<Asked>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Api {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Api {
    /// Everything that was asked so far, in order.
    pub fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    /// Plain HTTP. The script is given each request and how many came
    /// before it.
    pub async fn plain(script: impl Fn(&Asked, usize) -> Reply + Send + Sync + 'static) -> Api {
        Api::start(None, Arc::new(script)).await
    }

    /// HTTPS with the given server configuration.
    pub async fn tls(
        tls: Arc<rustls::ServerConfig>,
        script: impl Fn(&Asked, usize) -> Reply + Send + Sync + 'static,
    ) -> Api {
        Api::start(Some(tls), Arc::new(script)).await
    }

    async fn start(tls: Option<Arc<rustls::ServerConfig>>, script: Arc<Script>) -> Api {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let task = tokio::spawn(async move {
            let mut connection = 0usize;
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let number = connection;
                connection += 1;
                let script = script.clone();
                let seen = seen.clone();
                let tls = tls.clone();
                tokio::spawn(async move {
                    match tls {
                        Some(config) => {
                            let acceptor = tokio_rustls::TlsAcceptor::from(config);
                            if let Ok(stream) = acceptor.accept(stream).await {
                                let client = stream
                                    .get_ref()
                                    .1
                                    .peer_certificates()
                                    .and_then(|c| c.first())
                                    .map(|c| c.to_vec());
                                serve(stream, number, client, script, seen).await;
                            }
                        }
                        None => serve(stream, number, None, script, seen).await,
                    }
                });
            }
        });
        Api { addr, asked, task }
    }
}

async fn read_request<S: AsyncRead + Unpin>(
    stream: &mut S,
    connection: usize,
    client_cert: Option<Vec<u8>>,
) -> Option<Asked> {
    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|l| l.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Asked {
        method,
        target,
        headers,
        body,
        connection,
        client_cert,
    })
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        413 => "Request Entity Too Large",
        418 => "I'm a teapot",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    connection: usize,
    client_cert: Option<Vec<u8>>,
    script: Arc<Script>,
    seen: Arc<Mutex<Vec<Asked>>>,
) {
    loop {
        let Some(asked) = read_request(&mut stream, connection, client_cert.clone()).await else {
            return;
        };
        let before = {
            let mut seen = seen.lock().unwrap();
            seen.push(asked.clone());
            seen.len() - 1
        };
        let reply = match script(&asked, before) {
            Reply::Json(status, body) => Reply::JsonWith(status, body, Vec::new()),
            reply => reply,
        };
        match reply {
            Reply::JsonWith(status, body, more) => {
                let more: String = more
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}\r\n"))
                    .collect();
                let head = format!(
                    "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\n{more}Content-Length: {}\r\n\r\n",
                    status_text(status),
                    body.len()
                );
                if stream.write_all(head.as_bytes()).await.is_err()
                    || stream.write_all(body.as_bytes()).await.is_err()
                {
                    return;
                }
                let _ = stream.flush().await;
            }
            Reply::Hangup => return,
            reply => {
                let (lines, after) = match reply {
                    Reply::Lines(l) => (l, 0),
                    Reply::LinesThenSilence(l) => (l, 1),
                    Reply::LinesThenCut(l) => (l, 2),
                    _ => return,
                };
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
                if stream.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for line in lines {
                    let chunk = format!("{:x}\r\n{line}\n\r\n", line.len() + 1);
                    if stream.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                }
                match after {
                    0 => {
                        let _ = stream.write_all(b"0\r\n\r\n").await;
                        let _ = stream.flush().await;
                        return;
                    }
                    1 => {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                        return;
                    }
                    _ => return,
                }
            }
        }
    }
}

/// A time as HTTP writes it in `Date` (IMF-fixdate, RFC 9110), to the
/// second.
pub fn http_date(at: std::time::SystemTime) -> String {
    let secs = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let days = i64::try_from(secs / 86_400).unwrap();
    let rest = secs % 86_400;
    // Days to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[usize::try_from(days.rem_euclid(7)).unwrap()],
        MONTHS[usize::try_from(month - 1).unwrap()],
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// An authority and a server certificate for 127.0.0.1 signed by it: the
/// authority's PEM, for the client, and the server's configuration.
pub fn tls_pair() -> (String, Arc<rustls::ServerConfig>) {
    tls_pair_for("127.0.0.1")
}

/// The same, with the server's certificate made out for `name` (an
/// address or a DNS name) and for nothing else.
pub fn tls_pair_for(name: &str) -> (String, Arc<rustls::ServerConfig>) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, SanType};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.subject_alt_names.push(match name.parse() {
        Ok(address) => SanType::IpAddress(address),
        Err(_) => SanType::DnsName(name.try_into().unwrap()),
    });
    let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .unwrap();
    (ca.pem(), Arc::new(config))
}

/// A port of this host that drops what asks for a connection, as a
/// firewall does: its queue of connections is full and nobody takes one.
/// Closed when dropped.
pub struct Hole {
    pub addr: SocketAddr,
    _listener: std::net::TcpListener,
    _queued: Vec<std::net::TcpStream>,
}

impl Hole {
    pub fn new() -> Hole {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        rustix::net::listen(&listener, 0).unwrap();
        let mut queued = Vec::new();
        while let Ok(stream) =
            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300))
        {
            queued.push(stream);
            assert!(queued.len() < 16, "the port still takes connections");
        }
        Hole {
            addr,
            _listener: listener,
            _queued: queued,
        }
    }

    /// The port again, now with `api` behind it.
    pub async fn open_to(self, api: SocketAddr) -> tokio::task::JoinHandle<()> {
        let addr = self.addr;
        drop(self);
        let listener = TcpListener::bind(addr).await.unwrap();
        tokio::spawn(async move {
            while let Ok((mut from, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut to) = tokio::net::TcpStream::connect(api).await {
                        let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                    }
                });
            }
        })
    }
}
