//! A stand-in SMTP server for tests: it records what it receives and can
//! refuse. It speaks plain text, offers STARTTLS, or speaks TLS from the
//! first byte, with a certificate of its own CA. It holds its listener for
//! as long as it lives.
//!
//! Who a mail goes to decides some answers: `later@` is refused for now at
//! RCPT, `never@` for good; `datalater@` and `datanever@` are refused the
//! same at the end of the data.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Plain text; no STARTTLS offered.
    Plain,
    /// Plain text with STARTTLS offered.
    StartTls,
    /// TLS from the first byte.
    Tls,
}

/// How the stand-in treats every connection, changed while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Behaviour {
    /// Answers as described at the top.
    Normal,
    /// Refuses every recipient for now (451).
    RefuseForNow,
    /// Refuses every recipient for good (550).
    RefuseForGood,
    /// Accepts the connection and never says a word.
    Silent,
    /// Closes every connection at once.
    Drop,
    /// Closes the connection in the middle of the data.
    DropInData,
    /// Answers 535 to AUTH.
    RefuseSignIn,
}

/// A mail the stand-in accepted.
#[derive(Clone, Debug)]
pub struct Received {
    pub from: String,
    pub to: Vec<String>,
    /// Headers and body as sent, lines joined by `\n`.
    pub data: String,
}

impl Received {
    /// The value of the first header called `name`, unfolded.
    pub fn header(&self, name: &str) -> Option<String> {
        let head = self.data.split("\n\n").next().unwrap_or("");
        let mut found: Option<String> = None;
        for line in head.lines() {
            if line.starts_with([' ', '\t']) {
                if let Some(value) = found.as_mut() {
                    value.push_str(line.trim_start());
                }
                continue;
            }
            if found.is_some() {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case(name)
            {
                found = Some(value.trim().to_owned());
            }
        }
        found
    }

    /// The body, decoded from quoted-printable or base64.
    pub fn body(&self) -> String {
        let raw = self.data.split_once("\n\n").map(|(_, b)| b).unwrap_or("");
        match self
            .header("Content-Transfer-Encoding")
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("quoted-printable") => quoted_printable(raw),
            Some("base64") => base64(raw),
            _ => raw.to_owned(),
        }
    }
}

#[derive(Default)]
struct State {
    behaviour: Option<Behaviour>,
    mails: Vec<Received>,
    commands: Vec<String>,
    connections: usize,
}

pub struct StandIn {
    pub port: u16,
    /// The PEM of the CA that signed the stand-in's certificate.
    pub ca_pem: String,
    /// The PEM of a CA that signed nothing here.
    pub other_ca_pem: String,
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl StandIn {
    /// A stand-in on 127.0.0.1 whose certificate is for `127.0.0.1`.
    pub async fn start(mode: Mode) -> StandIn {
        StandIn::start_named(mode, "127.0.0.1").await
    }

    /// A stand-in whose certificate is for `name` alone.
    pub async fn start_named(mode: Mode, name: &str) -> StandIn {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (acceptor, ca_pem, other_ca_pem) = certificates(name);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            behaviour: Some(Behaviour::Normal),
            ..State::default()
        }));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    continue;
                };
                let state = shared.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let behaviour = {
                        let mut s = state.lock().unwrap();
                        s.connections += 1;
                        s.behaviour.unwrap_or(Behaviour::Normal)
                    };
                    match behaviour {
                        Behaviour::Silent => {
                            tokio::time::sleep(Duration::from_secs(120)).await;
                            drop(tcp);
                        }
                        Behaviour::Drop => drop(tcp),
                        _ => match mode {
                            Mode::Plain | Mode::StartTls => {
                                let offer = mode == Mode::StartTls;
                                if let Some(tcp) =
                                    session(tcp, &state, behaviour, true, offer).await
                                    && let Ok(tls) = acceptor.accept(tcp).await
                                {
                                    session(tls, &state, behaviour, false, false).await;
                                }
                            }
                            Mode::Tls => {
                                if let Ok(tls) = acceptor.accept(tcp).await {
                                    session(tls, &state, behaviour, true, false).await;
                                }
                            }
                        },
                    }
                });
            }
        });
        StandIn {
            port,
            ca_pem,
            other_ca_pem,
            state,
            task,
        }
    }

    pub fn set(&self, behaviour: Behaviour) {
        self.state.lock().unwrap().behaviour = Some(behaviour);
    }

    /// The mails accepted so far.
    pub fn mails(&self) -> Vec<Received> {
        self.state.lock().unwrap().mails.clone()
    }

    /// Every command received, in order, as sent.
    pub fn commands(&self) -> Vec<String> {
        self.state.lock().unwrap().commands.clone()
    }

    pub fn connections(&self) -> usize {
        self.state.lock().unwrap().connections
    }
}

/// One SMTP conversation. Answers the stream back when the client asked
/// for STARTTLS.
async fn session<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    state: &Mutex<State>,
    behaviour: Behaviour,
    greet: bool,
    offer_starttls: bool,
) -> Option<S> {
    let mut stream = BufReader::new(stream);
    if greet {
        stream
            .get_mut()
            .write_all(b"220 stand-in ESMTP\r\n")
            .await
            .ok()?;
    }
    let mut from = String::new();
    let mut to: Vec<String> = Vec::new();
    let mut data_answer = "250 2.0.0 queued as 1\r\n";
    let mut line = String::new();
    loop {
        line.clear();
        if stream.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let command = line.trim_end_matches(['\r', '\n']).to_owned();
        state.lock().unwrap().commands.push(command.clone());
        let upper = command.to_ascii_uppercase();
        let answer: String = if upper.starts_with("EHLO") {
            let mut s = String::from("250-stand-in\r\n250-AUTH PLAIN LOGIN\r\n");
            if offer_starttls {
                s.push_str("250-STARTTLS\r\n");
            }
            s.push_str("250 8BITMIME\r\n");
            s
        } else if upper == "STARTTLS" && offer_starttls {
            stream
                .get_mut()
                .write_all(b"220 2.0.0 go ahead\r\n")
                .await
                .ok()?;
            return Some(stream.into_inner());
        } else if upper.starts_with("AUTH") {
            if behaviour == Behaviour::RefuseSignIn {
                "535 5.7.8 credentials invalid\r\n".into()
            } else {
                "235 2.7.0 accepted\r\n".into()
            }
        } else if let Some(rest) = upper.strip_prefix("MAIL FROM:") {
            from = address_of(&command[command.len() - rest.len()..]);
            to.clear();
            data_answer = "250 2.0.0 queued as 1\r\n";
            "250 2.1.0 ok\r\n".into()
        } else if let Some(rest) = upper.strip_prefix("RCPT TO:") {
            let address = address_of(&command[command.len() - rest.len()..]);
            let lower = address.to_ascii_lowercase();
            if behaviour == Behaviour::RefuseForNow || lower.starts_with("later@") {
                "451 4.3.0 try again later\r\n".into()
            } else if behaviour == Behaviour::RefuseForGood || lower.starts_with("never@") {
                "550 5.1.1 no such user\r\n".into()
            } else {
                if lower.starts_with("datalater@") {
                    data_answer = "452 4.3.1 insufficient storage\r\n";
                } else if lower.starts_with("datanever@") {
                    data_answer = "554 5.7.1 rejected\r\n";
                }
                to.push(address);
                "250 2.1.5 ok\r\n".into()
            }
        } else if upper == "DATA" {
            stream.get_mut().write_all(b"354 go on\r\n").await.ok()?;
            let mut data = Vec::new();
            loop {
                line.clear();
                if stream.read_line(&mut line).await.ok()? == 0 {
                    return None;
                }
                if behaviour == Behaviour::DropInData {
                    return None;
                }
                let text = line.trim_end_matches(['\r', '\n']);
                if text == "." {
                    break;
                }
                // Undo dot-stuffing.
                data.push(text.strip_prefix('.').unwrap_or(text).to_owned());
            }
            if data_answer.starts_with('2') {
                state.lock().unwrap().mails.push(Received {
                    from: from.clone(),
                    to: to.clone(),
                    data: data.join("\n"),
                });
            }
            data_answer.into()
        } else if upper == "RSET" || upper == "NOOP" {
            "250 2.0.0 ok\r\n".into()
        } else if upper == "QUIT" {
            let _ = stream.get_mut().write_all(b"221 2.0.0 bye\r\n").await;
            return None;
        } else {
            "502 5.5.2 not implemented\r\n".into()
        };
        stream.get_mut().write_all(answer.as_bytes()).await.ok()?;
    }
}

/// `<a@b> SIZE=1` as `a@b`.
fn address_of(text: &str) -> String {
    let text = text.trim();
    let inner = text
        .strip_prefix('<')
        .and_then(|t| t.split_once('>'))
        .map(|(a, _)| a)
        .unwrap_or(text);
    inner.to_owned()
}

/// The acceptor of a certificate for `name`, the PEM of its CA, and the
/// PEM of another CA.
fn certificates(name: &str) -> (TlsAcceptor, String, String) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "stand-in CA");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec![name.to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &ca, &ca_key)
        .unwrap();
    let other_key = KeyPair::generate().unwrap();
    let mut other_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    other_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let other = other_params.self_signed(&other_key).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], key)
        .unwrap();
    (TlsAcceptor::from(Arc::new(config)), ca.pem(), other.pem())
}

fn quoted_printable(text: &str) -> String {
    let mut bytes = Vec::new();
    for line in text.split('\n') {
        let (line, soft) = match line.strip_suffix('=') {
            Some(l) => (l, true),
            None => (line, false),
        };
        let raw = line.as_bytes();
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'='
                && let Some(hex) = line.get(i + 1..i + 3)
                && let Ok(b) = u8::from_str_radix(hex, 16)
            {
                bytes.push(b);
                i += 3;
                continue;
            }
            bytes.push(raw[i]);
            i += 1;
        }
        if !soft {
            bytes.push(b'\n');
        }
    }
    let mut out = String::from_utf8_lossy(&bytes).into_owned();
    if out.ends_with('\n') && !text.ends_with('\n') {
        out.pop();
    }
    out
}

fn base64(text: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut count = 0;
    let mut bytes = Vec::new();
    for c in text.bytes() {
        let Some(value) = ALPHABET.iter().position(|&a| a == c) else {
            continue;
        };
        bits = bits << 6 | value as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    String::from_utf8_lossy(&bytes).replace("\r\n", "\n")
}
