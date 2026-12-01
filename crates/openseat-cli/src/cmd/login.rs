//! `login`, `logout` and `whoami`.
//!
//! Stage 1 has local accounts only, so signing in is an exchange of the
//! user name and password for a token (stage 1 §9).

use super::{Ctx, prompt_secret};
use crate::client::{Auth, Client, Payload};
use crate::config::{ConfigFile, Profile, Target, normalize_server};
use crate::output::{self, Failure, Result};
use openseat_types::api::auth::{
    self, MIN_PASSWORD_LEN, PasswordChangeRequired, PasswordRequest, TokenRequest, TokenResponse,
};
use openseat_types::api::tokens::{self, Token, TokenListQuery};
use openseat_types::api::users::{self, User};
use openseat_types::api::{Method, Page};
use openseat_types::error::ErrorCode;
use std::io::Write;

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
    /// Ask for the admin scope as well; for users with the admin role.
    #[arg(long)]
    admin: bool,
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

fn exchange(client: &Client, request: &TokenRequest) -> Result<TokenResponse> {
    client
        .send(
            Method::Post,
            auth::TOKEN.path,
            Payload::json(request)?,
            None,
            Auth::None,
        )?
        .parse()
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
    let client = Client::connect(&Target {
        profile: name.clone(),
        server: server.clone(),
        token: None,
    })?;
    if server.starts_with("http://") {
        eprintln!("warning: {server} is not an https address; the password is sent unencrypted");
    }

    let input = if args.password_stdin {
        Input::Stdin
    } else {
        Input::Terminal
    };
    let username = match args.username {
        Some(username) => username,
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
        label: args.label.unwrap_or_else(default_label),
        admin: args.admin,
    };
    let response = match exchange(&client, &request) {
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
            exchange(&client, &request)?
        }
        other => other?,
    };

    file.profiles.insert(
        name.clone(),
        Profile {
            server: server.clone(),
            token: Some(response.token.clone()),
            username: Some(request.username.clone()),
            token_label: Some(request.label.clone()),
            token_expires_at: Some(response.expires_at),
            token_id: response.id,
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
        "username": request.username,
        "expires_at": response.expires_at,
    });
    ctx.out.emit(&summary, || {
        println!(
            "Signed in to {server} as {}. The token is stored in profile `{name}` and expires at {}.",
            output::clean(&request.username),
            response.expires_at
        );
    });
    Ok(())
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
