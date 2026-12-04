//! Sending one mail to the operator's SMTP server.
//!
//! Each mail has a connection of its own, made step by step: connect and
//! greet, STARTTLS when it is required, sign in, one mail, quit. Connecting
//! up to the end of signing in, and the mail itself, each have 30 seconds.
//! With `tls` and `starttls` the server's certificate and name are always
//! checked; there is no way to switch that off.

use lettre::address::Envelope;
use lettre::message::Mailbox;
use lettre::message::header::{ContentType, HeaderName, HeaderValue};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{
    AsyncSmtpConnection, Certificate, CertificateStore, TlsParameters,
};
use lettre::transport::smtp::extension::ClientId;
use openseat_types::config::{EmailConfig, MailEncryption};
use openseat_types::mail::{Address, MailMessage, SendError, parse_sender};
use openseat_types::ports::{MailSender, PortFuture};
use std::fmt;
use std::time::{Duration, SystemTime};

/// How long connecting, and sending one mail, may each take.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// The longest server answer or error kept, in characters.
const MESSAGE_CHARS: usize = 300;

/// The operator's SMTP server, as `[email]` describes it.
pub struct Smtp {
    host: String,
    port: u16,
    encryption: MailEncryption,
    tls: Option<TlsParameters>,
    credentials: Option<Credentials>,
    from: Mailbox,
    hello: ClientId,
    hub_host: String,
    timeout: Duration,
}

impl fmt::Debug for Smtp {
    // Never the credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Smtp")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("encryption", &self.encryption.as_str())
            .field("signs_in", &self.credentials.is_some())
            .finish_non_exhaustive()
    }
}

impl Smtp {
    /// The sender for `email`, whose host must be set. `ca_pem` is the
    /// content of `email.ca_file` and `password` that of
    /// `email.password_file`; the Hub reads both. `hub_host` is the name
    /// the Hub greets the server with and puts in each `Message-ID`.
    pub fn from_config(
        email: &EmailConfig,
        hub_host: &str,
        ca_pem: Option<&[u8]>,
        password: Option<String>,
    ) -> Result<Smtp, String> {
        let host = email
            .host
            .clone()
            .ok_or_else(|| "email.host is not set".to_owned())?;
        // An IPv6 address may be written in brackets; the name checked in
        // the certificate is the address itself.
        let bare = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let tls = match email.encryption {
            MailEncryption::None => None,
            MailEncryption::Tls | MailEncryption::Starttls => {
                let mut builder = TlsParameters::builder(bare.clone());
                if let Some(pem) = ca_pem {
                    // Only the certificates of the file are trusted.
                    let certificate = Certificate::from_pem(pem)
                        .map_err(|e| format!("email.ca_file holds no certificate: {e}"))?;
                    builder = builder
                        .certificate_store(CertificateStore::None)
                        .add_root_certificate(certificate);
                }
                Some(
                    builder
                        .build_rustls()
                        .map_err(|e| format!("the TLS settings for email.host: {e}"))?,
                )
            }
        };
        let credentials = match (&email.username, password) {
            (Some(user), Some(password)) => Some(Credentials::new(user.clone(), password)),
            (None, None) => None,
            _ => return Err("email.username and email.password_file go together".to_owned()),
        };
        let from_text = email
            .from
            .as_deref()
            .ok_or_else(|| "email.from is not set".to_owned())?;
        let (name, address) = parse_sender(from_text).map_err(|e| e.to_string())?;
        let from = Mailbox::new(name, lettre_address(&address)?);
        Ok(Smtp {
            host: bare,
            port: email.port(),
            encryption: email.encryption,
            tls,
            credentials,
            from,
            hello: ClientId::Domain(hub_host.to_owned()),
            hub_host: hub_host.to_owned(),
            timeout: TIMEOUT,
        })
    }

    /// The same sender with another time limit, for tests.
    pub fn with_timeout(mut self, timeout: Duration) -> Smtp {
        self.timeout = timeout;
        self
    }

    /// Sends `message`; answers the server's answer to it.
    pub async fn deliver(&self, message: &MailMessage) -> Result<String, SendError> {
        let (envelope, bytes) = self.build(message)?;
        let mut connection = match tokio::time::timeout(self.timeout, self.connect()).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(server_error("the server did not answer in time")),
        };
        let sent = tokio::time::timeout(self.timeout, connection.send(&envelope, &bytes)).await;
        let result = match sent {
            Ok(Ok(response)) => {
                let lines: Vec<&str> = response.message().collect();
                Ok(clean(&format!("{} {}", response.code(), lines.join(" "))))
            }
            Ok(Err(error)) => Err(SendError {
                for_good: error.is_permanent(),
                // A refusal is of this mail; anything else, of the server.
                server: !error.is_permanent() && !error.is_transient(),
                message: describe(&error),
            }),
            Err(_) => Err(server_error("the server did not take the mail in time")),
        };
        // The mail is decided; a slow or failed goodbye changes nothing.
        let _ = tokio::time::timeout(Duration::from_secs(5), connection.quit()).await;
        result
    }

    async fn connect(&self) -> Result<AsyncSmtpConnection, SendError> {
        let implicit = match self.encryption {
            MailEncryption::Tls => self.tls.clone(),
            _ => None,
        };
        let mut connection = AsyncSmtpConnection::connect_tokio1(
            (self.host.as_str(), self.port),
            Some(self.timeout),
            &self.hello,
            implicit,
            None,
        )
        .await
        .map_err(|e| server_error(&describe(&e)))?;
        if self.encryption == MailEncryption::Starttls {
            // Required, never optional: no STARTTLS, no mail.
            if !connection.can_starttls() {
                connection.abort().await;
                return Err(server_error("the server does not offer STARTTLS"));
            }
            let parameters = self
                .tls
                .clone()
                .ok_or_else(|| server_error("no TLS settings"))?;
            connection
                .starttls(parameters, &self.hello)
                .await
                .map_err(|e| server_error(&describe(&e)))?;
        }
        if let Some(credentials) = &self.credentials
            && let Err(error) = connection
                .auth(&[Mechanism::Plain, Mechanism::Login], credentials)
                .await
        {
            connection.abort().await;
            return Err(server_error(&format!("signing in: {}", describe(&error))));
        }
        Ok(connection)
    }

    /// The envelope and the bytes of the mail, headers included.
    fn build(&self, message: &MailMessage) -> Result<(Envelope, Vec<u8>), SendError> {
        let refused = |e: String| SendError {
            for_good: true,
            server: false,
            message: e,
        };
        let to = Mailbox::new(None, lettre_address(&message.to).map_err(refused)?);
        let id = format!("<{}@{}>", uuid::Uuid::new_v4().simple(), self.hub_host);
        let mut mail = lettre::Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(one_line(&message.subject))
            .date(SystemTime::now())
            .message_id(Some(id))
            .header(ContentType::TEXT_PLAIN)
            .body(message.body.clone())
            .map_err(|e| refused(e.to_string()))?;
        mail.headers_mut().insert_raw(HeaderValue::new(
            HeaderName::new_from_ascii_str("Auto-Submitted"),
            "auto-generated".to_owned(),
        ));
        Ok((mail.envelope().clone(), mail.formatted()))
    }
}

impl MailSender for Smtp {
    fn send<'a>(&'a self, message: &'a MailMessage) -> PortFuture<'a, Result<String, SendError>> {
        Box::pin(self.deliver(message))
    }
}

fn lettre_address(address: &Address) -> Result<lettre::Address, String> {
    lettre::Address::new(address.local(), address.domain()).map_err(|e| e.to_string())
}

fn server_error(message: &str) -> SendError {
    SendError {
        for_good: false,
        server: true,
        message: clean(message),
    }
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// An error with its causes, so that a certificate that does not match
/// says so. The server's own words are in it; the credentials never are.
fn describe(error: &lettre::transport::smtp::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let line = cause.to_string();
        if !text.contains(&line) {
            text.push_str(": ");
            text.push_str(&line);
        }
        source = cause.source();
    }
    clean(&text)
}

/// One line of at most [`MESSAGE_CHARS`] characters: what a server says is
/// shown to an administrator and kept in no header.
fn clean(text: &str) -> String {
    one_line(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MESSAGE_CHARS)
        .collect()
}
