//! `login`, `logout` and `whoami`.
//!
//! Where the server lists a sign-in provider, signing in goes through the
//! browser: the CLI shows a code, the user approves it on the Hub's page,
//! and the CLI collects the token (the device authorisation grant).
//! Otherwise, or with `--password`, it is an exchange of the user name and
//! password for a token (stage 1 §9).

use super::{Ctx, prompt_secret};
use crate::client::{Auth, Client, Payload};
use crate::config::{ConfigFile, Profile, Target, normalize_server};
use crate::output::{self, Failure, Result};
use openseat_types::api::auth::{
    self, MIN_PASSWORD_LEN, PasswordChangeRequired, PasswordRequest, TokenRequest, TokenResponse,
};
use openseat_types::api::device::{
    self, DevicePollError, DeviceRequest, DeviceResponse, DeviceTokenRequest,
};
use openseat_types::api::meta::Meta;
use openseat_types::api::tokens::{self, Token, TokenListQuery, TokenScope};
use openseat_types::api::users::{self, User};
use openseat_types::api::{Method, Page};
use openseat_types::config::{ProviderKind, is_loopback_http_url};
use openseat_types::error::ErrorCode;
use std::io::Write;
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct LoginArgs {
    /// The user name; asked for when absent.
    #[arg(short, long)]
    username: Option<String>,
    /// Read the password from standard input instead of asking: its first
    /// line. If the account has a one-time password, the second line is the
    /// new password.
    #[arg(long, requires = "username")]
    password_stdin: bool,
    /// Sign in with a user name and password even where the server offers
    /// sign-in through the browser. For local accounts, or with
    /// `--provider` for accounts of the Hub's host.
    #[arg(long)]
    password: bool,
    /// With a user name and password: the id of the Hub's provider of type
    /// `pam`, whose accounts are those of the Hub's host. The password is
    /// read from the terminal, or from standard input with
    /// `--password-stdin`.
    #[arg(long, value_name = "ID")]
    provider: Option<String>,
    /// Ask for the admin scope as well; for accounts that hold a server permission.
    #[arg(long)]
    admin: bool,
    /// Prove who you are again, for what needs a sign-in within the last
    /// 15 minutes. Through the browser, the page asks for your password or
    /// sends you to sign in again at your provider. A sign-in with a
    /// password is always recent.
    #[arg(long)]
    fresh: bool,
    /// What the token is for, shown in the list of tokens.
    #[arg(long)]
    label: Option<String>,
}

/// Where passwords come from.
enum Input {
    Terminal,
    Stdin,
}

fn too_short() -> String {
    format!("a password has at least {MIN_PASSWORD_LEN} characters")
}

impl Input {
    fn password(&self) -> Result<String> {
        match self {
            Input::Terminal => prompt_secret("Password: "),
            Input::Stdin => output::read_line()
                .filter(|line| !line.is_empty())
                .ok_or_else(|| Failure::usage("standard input has no password on its first line")),
        }
    }

    fn new_password(&self) -> Result<String> {
        match self {
            Input::Terminal => loop {
                let first = prompt_secret("New password: ")?;
                if first.chars().count() < MIN_PASSWORD_LEN {
                    eprintln!("{}; try again.", too_short());
                    continue;
                }
                if prompt_secret("New password again: ")? == first {
                    return Ok(first);
                }
                eprintln!("The two do not match; try again.");
            },
            Input::Stdin => {
                let new = output::read_line()
                    .filter(|line| !line.is_empty())
                    .ok_or_else(|| {
                        Failure::usage(
                            "this account has a one-time password that must be replaced: give the new password as the second line of standard input",
                        )
                    })?;
                if new.chars().count() < MIN_PASSWORD_LEN {
                    return Err(Failure::usage(too_short()));
                }
                Ok(new)
            }
        }
    }
}

fn default_label() -> String {
    let host = ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty());
    match host {
        Some(host) => format!("openseat CLI on {host}"),
        None => "openseat CLI".to_owned(),
    }
}

/// The exchange of a password for a token. For a host account the CLI
/// sends its stored token of this Hub along, if it has one: a valid token
/// of the same account counts as a browser known to it, which the Hub's
/// counter of failures for the name does not hold back.
fn exchange(client: &Client, request: &TokenRequest) -> Result<TokenResponse> {
    let auth = if request.provider.is_some() && client.has_token() {
        Auth::Token
    } else {
        Auth::None
    };
    client
        .send(
            Method::Post,
            auth::TOKEN.path,
            Payload::json(request)?,
            None,
            auth,
        )?
        .parse()
}

/// Refuses, before anything is sent, a host password for a server that
/// would carry it in clear, or for a provider that is not of host
/// accounts.
fn check_host_provider(server: &str, id: &str, meta: Option<&Meta>) -> Result<()> {
    if server.starts_with("http://") && !is_loopback_http_url(server) {
        return Err(Failure::usage(format!(
            "{server} is not an https address: a host password is sent only over HTTPS, or to a \
             Hub on this machine. Use the Hub's https address"
        )));
    }
    let Some(meta) = meta else {
        return Ok(());
    };
    match meta.providers.iter().find(|p| p.id == id) {
        Some(p) if p.kind == Some(ProviderKind::Pam) => Ok(()),
        Some(_) => Err(Failure::usage(format!(
            "the provider `{}` of {server} is not one of host accounts (type `pam`); sign in \
             through it with `openseat login` without `--provider`",
            output::clean(id)
        ))),
        None => Err(Failure::usage(format!(
            "{server} has no provider `{}`; `openseat login` without `--provider` shows the \
             ways to sign in",
            output::clean(id)
        ))),
    }
}

pub fn login(ctx: &Ctx, args: LoginArgs) -> Result<()> {
    let mut file = ConfigFile::load()?;
    let name = ctx.overrides.profile_name(&file);
    let server = ctx
        .overrides
        .server()
        .or_else(|| file.profiles.get(&name).map(|p| p.server.clone()))
        .ok_or_else(|| {
            Failure::usage("name the server: `openseat login --server https://hub.example.com`")
        })?;
    let server = normalize_server(&server)?;
    if let Some(id) = &args.provider {
        check_host_provider(&server, id, None)?;
    }
    // With `--provider`, the stored token of this Hub goes along.
    let stored = args
        .provider
        .as_ref()
        .and_then(|_| file.profiles.get(&name))
        .filter(|p| normalize_server(&p.server).is_ok_and(|s| s == server))
        .and_then(|p| p.token.clone());
    let client = Client::connect(&Target {
        profile: name.clone(),
        server: server.clone(),
        token: stored,
    })?;
    if let Some(id) = &args.provider {
        check_host_provider(&server, id, Some(&client.meta))?;
    }
    let label = args.label.clone().unwrap_or_else(default_label);
    let by_password = args.password
        || args.password_stdin
        || args.provider.is_some()
        || client.meta.providers.is_empty();
    let signed_in = if by_password {
        if server.starts_with("http://") {
            eprintln!(
                "warning: {server} is not an https address; the password is sent unencrypted"
            );
        }
        with_password(&client, &args, label)?
    } else {
        if server.starts_with("http://") {
            eprintln!(
                "warning: {server} is not an https address; the token is sent unencrypted, and \
                 so is what you type on its sign-in page"
            );
        }
        through_the_browser(&client, args.admin, args.fresh, label)?
    };

    file.profiles.insert(
        name.clone(),
        Profile {
            server: server.clone(),
            token: Some(signed_in.token.clone()),
            username: Some(signed_in.username.clone()),
            token_label: Some(signed_in.label.clone()),
            token_expires_at: Some(signed_in.expires_at),
            token_id: signed_in.token_id,
        },
    );
    if file.current.is_none() {
        file.current = Some(name.clone());
    }
    file.save()?;

    // The token itself is never printed.
    let summary = serde_json::json!({
        "server": server,
        "profile": name,
        "username": signed_in.username,
        "expires_at": signed_in.expires_at,
    });
    ctx.out.emit(&summary, || {
        println!(
            "Signed in to {server} as {}. The token is stored in profile `{name}` and expires at {}.",
            output::clean(&signed_in.username),
            signed_in.expires_at
        );
    });
    Ok(())
}

/// What a sign-in gave, for the profile.
struct SignedIn {
    token: String,
    token_id: Option<openseat_types::id::TokenId>,
    username: String,
    label: String,
    expires_at: openseat_types::api::Timestamp,
}

/// The exchange of a user name and password for a token.
fn with_password(client: &Client, args: &LoginArgs, label: String) -> Result<SignedIn> {
    let input = if args.password_stdin {
        Input::Stdin
    } else {
        Input::Terminal
    };
    let username = match &args.username {
        Some(username) => username.clone(),
        None => {
            eprint!("Username: ");
            let _ = std::io::stderr().flush();
            output::read_line()
                .map(|line| line.trim().to_owned())
                .filter(|line| !line.is_empty())
                .ok_or_else(|| Failure::usage("no user name was given; pass `--username`"))?
        }
    };
    let mut request = TokenRequest {
        username,
        password: input.password()?,
        label,
        admin: args.admin,
        provider: args.provider.clone(),
    };
    let response = match exchange(client, &request) {
        Err(Failure::Api(body)) if body.code == ErrorCode::AuthPasswordChangeRequired => {
            let detail: PasswordChangeRequired = body
                .detail
                .clone()
                .and_then(|d| serde_json::from_value(d).ok())
                .ok_or_else(|| {
                    Failure::unreachable(
                        "the server asks for a new password but sent no change token; change the password in the browser",
                    )
                })?;
            eprintln!(
                "This account has a one-time password. Choose a new one of at least {MIN_PASSWORD_LEN} characters."
            );
            let new_password = input.new_password()?;
            client.send(
                Method::Post,
                auth::PASSWORD.path,
                Payload::json(&PasswordRequest {
                    new_password: new_password.clone(),
                    current_password: None,
                })?,
                None,
                Auth::Bearer(&detail.change_token),
            )?;
            eprintln!("The password is changed.");
            request.password = new_password;
            exchange(client, &request)?
        }
        other => other?,
    };
    Ok(SignedIn {
        token: response.token,
        token_id: response.id,
        username: request.username,
        label: request.label,
        expires_at: response.expires_at,
    })
}

/// The shortest pause between two polls, whatever the server says.
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// The longest pause between two polls, whatever the server says.
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// The longest the command waits for the approval, whatever the server
/// says.
const MAX_EXPIRES_IN: Duration = Duration::from_secs(30 * 60);
/// What `slow_down` adds to the pause (RFC 8628).
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);

/// Sign-in through the browser: shows the code and the page's address,
/// then waits until the user approves or denies there, or the code
/// expires.
fn through_the_browser(
    client: &Client,
    admin: bool,
    fresh: bool,
    label: String,
) -> Result<SignedIn> {
    let scopes = admin.then(|| {
        vec![
            TokenScope::Read,
            TokenScope::DEPLOY,
            TokenScope::RUN,
            TokenScope::Admin,
        ]
    });
    let started: DeviceResponse = client
        .send(
            Method::Post,
            device::START.path,
            Payload::json(&DeviceRequest {
                label: label.clone(),
                scopes,
                fresh,
            })?,
            None,
            Auth::None,
        )?
        .parse()?;
    // The server's numbers are taken within limits: a time no clock can
    // hold, or a pause of a year, is a fault of the server and not a wish.
    let expires_in = started.expires_in.clamp(1, MAX_EXPIRES_IN.as_secs());
    let interval =
        Duration::from_secs(started.interval).clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL);
    let minutes = expires_in.div_ceil(60).max(1);
    eprintln!("To sign in, open this page in a browser and sign in there:");
    eprintln!();
    eprintln!("    {}", output::clean(&started.verification_uri));
    eprintln!();
    eprintln!("Then type this code:");
    eprintln!();
    eprintln!("    {}", output::clean(&started.user_code));
    eprintln!();
    eprintln!(
        "The page shows this request as `{}`. Approve it only there, and only this code.",
        output::clean(&label)
    );
    if admin {
        eprintln!("The `admin` scope makes the page ask you to sign in again.");
    } else if fresh {
        eprintln!("`--fresh` makes the page ask you to sign in again.");
    }
    eprintln!("Waiting for the approval; the code is valid for {minutes} minutes.");

    let deadline = Instant::now() + Duration::from_secs(expires_in);
    let mut pause = interval;
    let request = DeviceTokenRequest {
        device_code: started.device_code.clone(),
    };
    let expired = || {
        Failure::NotSignedIn(
            "the code expired before the sign-in was approved. Run `openseat login` again."
                .to_owned(),
        )
    };
    loop {
        if Instant::now() + pause > deadline {
            return Err(expired());
        }
        std::thread::sleep(pause);
        match client.device_token(&request)? {
            Ok(response) => {
                return Ok(SignedIn {
                    token: response.token,
                    token_id: Some(response.id),
                    username: response.user,
                    label,
                    expires_at: response.expires_at,
                });
            }
            Err(answer) => match answer.error {
                DevicePollError::AuthorizationPending => {}
                DevicePollError::SlowDown => {
                    pause = (pause + SLOW_DOWN_STEP).min(MAX_POLL_INTERVAL);
                }
                DevicePollError::ExpiredToken => return Err(expired()),
                DevicePollError::AccessDenied => {
                    return Err(Failure::NotSignedIn(
                        "the sign-in was denied in the browser (access_denied). Nothing was \
                         granted."
                            .to_owned(),
                    ));
                }
            },
        }
    }
}

/// Finds the stored token among the user's tokens. The server does not say
/// which token a request came with, so it is recognised by the label and
/// expiry that were stored at sign-in.
fn find_token(client: &Client, profile: &Profile) -> Result<Option<Token>> {
    let (Some(label), Some(expires_at)) = (&profile.token_label, profile.token_expires_at) else {
        return Ok(None);
    };
    let page: Page<Token> = client.list_all(|after| {
        format!(
            "{}{}",
            tokens::LIST.path,
            TokenListQuery {
                limit: Some(200),
                after,
                user: None
            }
            .to_query()
        )
    })?;
    let mut matching = page
        .items
        .into_iter()
        .filter(|t| &t.label == label && t.expires_at == expires_at);
    let first = matching.next();
    // Two that look the same: revoking a guess could end another session.
    Ok(first.filter(|_| matching.next().is_none()))
}

pub fn logout(ctx: &Ctx) -> Result<()> {
    let mut file = ConfigFile::load()?;
    let name = ctx.overrides.profile_name(&file);
    let Some(profile) = file.profiles.get(&name).cloned() else {
        return Err(Failure::usage(format!(
            "there is no profile `{name}`; nothing is stored to sign out of"
        )));
    };
    let mut revoked = false;
    if profile.token.is_some() {
        let attempt = normalize_server(&profile.server).and_then(|server| {
            let client = Client::connect(&Target {
                profile: name.clone(),
                server,
                token: profile.token.clone(),
            })?;
            // The id the server gave at sign-in; a profile written before
            // servers sent it is matched by label and expiry.
            let id = match profile.token_id {
                Some(id) => Some(id),
                None => find_token(&client, &profile)?.map(|token| token.id),
            };
            match id {
                Some(id) => {
                    client.send(
                        Method::Delete,
                        &tokens::token_path(id),
                        Payload::Empty,
                        None,
                        Auth::Token,
                    )?;
                    Ok(true)
                }
                None => Ok(false),
            }
        });
        match attempt {
            Ok(done) => revoked = done,
            Err(failure) => {
                eprintln!("warning: the token could not be revoked on the server:");
                ctx.out.failure(&failure);
            }
        }
    }
    if let Some(stored) = file.profiles.get_mut(&name) {
        stored.token = None;
        stored.token_label = None;
        stored.token_expires_at = None;
        stored.token_id = None;
    }
    file.save()?;
    let summary = serde_json::json!({
        "profile": name, "server": profile.server, "revoked": revoked,
    });
    ctx.out.emit(&summary, || {
        if profile.token.is_none() {
            println!("Profile `{name}` had no token.");
        } else if revoked {
            println!(
                "Signed out of {}: the token is deleted here and revoked on the server.",
                profile.server
            );
        } else {
            println!(
                "Signed out of {}: the token is deleted here. It was not revoked on the server; \
                 it stays valid until it expires unless you revoke it with `openseat tokens revoke`.",
                profile.server
            );
        }
    });
    Ok(())
}

pub fn whoami(ctx: &Ctx) -> Result<()> {
    let target = ctx.overrides.resolve()?;
    let client = Client::connect(&target)?;
    let user: User = client.get(users::ME.path)?;
    ctx.out.emit(&user, || {
        println!("user:    {}", output::clean(&user.name));
        println!("role:    {}", output::word(&user.role));
        if let Some(email) = &user.email {
            println!("email:   {}", output::clean(email));
        }
        if !user.groups.is_empty() {
            println!("groups:  {}", output::clean(&user.groups.join(", ")));
        }
        println!(
            "server:  {} (version {})",
            client.server,
            output::clean(&client.meta.server_version)
        );
        println!("profile: {}", target.profile);
    });
    Ok(())
}
