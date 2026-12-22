//! The commands, and what they share.

pub mod addresses;
pub mod admin;
pub mod content_types;
pub mod deploy;
pub mod init;
pub mod integrations;
pub mod login;
pub mod mail;
pub mod notify;
pub mod params;
pub mod roles;
pub mod runs;
pub mod schedule;
pub mod space;
pub mod variants;

use crate::client::Client;
use crate::config::Overrides;
use crate::output::{Failure, Output, Result};
use openseat_types::api::changes::{Change, ChangeState, change_path};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::SpaceName;
use openseat_types::project::{self, ProjectFile};
use std::path::Path;
use std::time::{Duration, Instant};

/// What every command gets: how to print, and which server to talk to.
pub struct Ctx {
    pub out: Output,
    pub overrides: Overrides,
}

impl Ctx {
    /// Connects to the server and checks that it speaks this CLI's API.
    pub fn client(&self) -> Result<Client> {
        Client::connect(&self.overrides.resolve()?)
    }
}

/// Reads and checks `openseat.toml` of a project directory.
pub fn read_project(dir: &Path) -> Result<ProjectFile> {
    let path = dir.join(project::FILE_NAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Failure::usage(format!(
                "there is no {} in {}; write one with `openseat init`",
                project::FILE_NAME,
                dir.display()
            )));
        }
        Err(e) => {
            return Err(Failure::usage(format!(
                "cannot read {}: {e}",
                path.display()
            )));
        }
    };
    Ok(ProjectFile::parse(&text)?)
}

/// The space a command is about: the one named, or the one of the project
/// file in the current directory.
pub fn space_name(named: Option<&str>) -> Result<SpaceName> {
    match named {
        Some(name) => name
            .parse()
            .map_err(|e: openseat_types::id::InvalidId| Failure::usage(e.0)),
        None => match read_project(Path::new(".")) {
            Ok(file) => Ok(file.space.name),
            Err(Failure::Usage(_)) => Err(Failure::usage(
                "name the space with `--space <name>`, or run the command in a directory with an openseat.toml",
            )),
            Err(other) => Err(other),
        },
    }
}

/// Follows a change until it has ended. A failed change is a failure.
pub fn wait_change(client: &Client, out: &Output, mut change: Change) -> Result<Change> {
    let started = Instant::now();
    let mut shown = None;
    loop {
        if shown != Some(change.state) && !change.state.is_terminal() {
            out.progress(&match change.state {
                ChangeState::Queued => {
                    "Waiting for a deployment or change of the same space to end...".to_owned()
                }
                _ => {
                    "Starting an instance with the change; the old ones keep serving...".to_owned()
                }
            });
            shown = Some(change.state);
        }
        match change.state {
            ChangeState::Succeeded => return Ok(change),
            ChangeState::Failed => {
                return Err(match change.error {
                    Some(error) => error.into(),
                    None => Error::new(
                        ErrorCode::SettingsNewSpecNotReady,
                        format!("change {} failed and the server gave no reason", change.id),
                    )
                    .into(),
                });
            }
            _ => {}
        }
        if started.elapsed() > Duration::from_secs(1800) {
            return Err(Failure::unreachable(format!(
                "change {} has not ended after 30 minutes; it continues on the server",
                change.id
            )));
        }
        std::thread::sleep(Duration::from_millis(500));
        change = client.get(&change_path(change.id))?;
    }
}

/// Reads a secret from the terminal without showing it.
pub fn prompt_secret(prompt: &str) -> Result<String> {
    rpassword::prompt_password(prompt).map_err(|e| {
        Failure::usage(format!(
            "cannot read from the terminal ({e}); in a script, pass the value on standard input"
        ))
    })
}

/// A role from its text, for a `--role` argument. Only the words this
/// command line can set are taken: `unknown` and anything else is refused.
pub fn parse_known_role<T: std::str::FromStr<Err = openseat_types::api::UnknownRole>>(
    text: &str,
) -> std::result::Result<T, String> {
    text.parse::<T>().map_err(|e| e.to_string())
}

/// A value of an API enum from its text, for a command-line argument.
pub fn parse_word<T: serde::de::DeserializeOwned>(text: &str) -> std::result::Result<T, String> {
    serde_json::from_value(serde_json::Value::String(text.to_owned()))
        .map_err(|e| e.to_string().replace("unknown variant", "unknown value"))
}
