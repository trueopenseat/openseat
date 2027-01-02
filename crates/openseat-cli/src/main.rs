//! The openseat command-line client.

mod answers;
mod bundle;
mod client;
mod cmd;
mod config;
mod mix;
mod output;

use clap::{Parser, Subcommand};
use std::process::ExitCode;

/// Deploy and operate spaces on an Open Seat Hub.
#[derive(Parser)]
#[command(name = "openseat", version = openseat_types::VERSION, about, max_term_width = 100)]
struct Cli {
    /// Print the result as JSON, in the shapes of the API.
    #[arg(long, global = true)]
    json: bool,
    /// The server address; overrides the profile and OPENSEAT_SERVER.
    #[arg(long, global = true, value_name = "URL")]
    server: Option<String>,
    /// The profile to use; overrides OPENSEAT_PROFILE.
    #[arg(long, global = true, value_name = "NAME")]
    profile: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in with a user name and password, and store a token.
    Login(cmd::login::LoginArgs),
    /// Delete the stored token and revoke it on the server.
    Logout,
    /// Show the account and server in use.
    Whoami,
    /// Write openseat.toml for a project directory.
    Init(cmd::init::InitArgs),
    /// Bundle the project, upload it, deploy it and follow it to the end.
    Deploy(cmd::deploy::DeployArgs),
    /// Start a run of a script or a document.
    Run(cmd::runs::RunArgs),
    /// List the runs of a space; show, cancel or read one.
    Runs(cmd::runs::RunsArgs),
    /// Show the parameters a script or a document declares.
    Params(cmd::params::ParamsArgs),
    /// List the variants of a document, with their addresses and what each
    /// shows.
    Variants(cmd::variants::VariantsArgs),
    /// Show, set, clear, pause or resume the schedule of a script or a
    /// document.
    Schedule(cmd::schedule::ScheduleArgs),
    /// Show or set whom the runs of a script or a document are mailed to.
    Mail(cmd::mail::MailArgs),
    /// Show, set, rotate the secret of, test or clear the notification of a space.
    Notify(cmd::notify::NotifyArgs),
    /// Your own account: switch mail from this Hub off or on.
    Account(cmd::mail::AccountArgs),
    /// Show a space and its instances, or every space with --all.
    Status(cmd::space::StatusArgs),
    /// Print what a space's instances wrote.
    Logs(cmd::space::LogsArgs),
    /// Print what happened to a space.
    Events(cmd::space::EventsArgs),
    /// List the versions of a space.
    Versions(cmd::space::SpaceArg),
    /// Activate an earlier version.
    Rollback(cmd::space::RollbackArgs),
    /// Show or change a space's settings without deploying.
    Settings(cmd::space::SettingsArgs),
    /// List, set or remove a space's secrets.
    Secrets(cmd::space::SecretsArgs),
    /// Show or change who may open and change a space.
    Access(cmd::space::AccessArgs),
    /// List a space's addresses; add or remove an alias, choose the primary.
    Addresses(cmd::addresses::AddressesArgs),
    /// Replace a space's instances.
    Restart(cmd::space::RestartArgs),
    /// Clear what the Rust builds of a space keep for later ones.
    Cache(cmd::cache::CacheArgs),
    /// Delete a space with its versions, settings and secrets.
    Delete(cmd::space::DeleteArgs),
    /// The content types installed on the server.
    ContentTypes(cmd::content_types::ContentTypesArgs),
    /// Create, list and revoke your own tokens.
    Tokens(cmd::admin::OwnTokensArgs),
    /// Galaxies: spaces that a team owns together, and their members.
    Galaxy(cmd::galaxy::GalaxyArgs),
    /// Move a space into a galaxy, or out of one to an account. `status
    /// --all` lists the spaces.
    Spaces(cmd::spaces::SpacesArgs),
    /// Your connections to external services such as GitHub.
    Integrations(cmd::integrations::IntegrationsArgs),
    /// Show, set or clear a space's Git source.
    Source(cmd::integrations::SourceArgs),
    /// Administration; needs the admin role and a token from `login --admin`.
    Admin(cmd::admin::AdminArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let ctx = cmd::Ctx {
        out: output::Output { json: cli.json },
        overrides: config::Overrides {
            server: cli.server,
            profile: cli.profile,
        },
    };
    let result = match cli.command {
        Command::Login(args) => cmd::login::login(&ctx, args),
        Command::Logout => cmd::login::logout(&ctx),
        Command::Whoami => cmd::login::whoami(&ctx),
        Command::Init(args) => cmd::init::init(&ctx, args),
        Command::Deploy(args) => cmd::deploy::deploy(&ctx, args),
        Command::Run(args) => cmd::runs::run(&ctx, args),
        Command::Runs(args) => cmd::runs::runs(&ctx, args),
        Command::Params(args) => cmd::params::params(&ctx, args),
        Command::Variants(args) => cmd::variants::variants(&ctx, args),
        Command::Schedule(args) => cmd::schedule::schedule(&ctx, args),
        Command::Mail(args) => cmd::mail::mail(&ctx, args),
        Command::Notify(args) => cmd::notify::notify(&ctx, args),
        Command::Account(args) => cmd::mail::account(&ctx, args),
        Command::Status(args) => cmd::space::status(&ctx, args),
        Command::Logs(args) => cmd::space::logs(&ctx, args),
        Command::Events(args) => cmd::space::events(&ctx, args),
        Command::Versions(args) => cmd::space::versions(&ctx, args),
        Command::Rollback(args) => cmd::space::rollback(&ctx, args),
        Command::Settings(args) => cmd::space::settings(&ctx, args),
        Command::Secrets(args) => cmd::space::secrets(&ctx, args),
        Command::Access(args) => cmd::space::access(&ctx, args),
        Command::Addresses(args) => cmd::addresses::run(&ctx, args),
        Command::Restart(args) => cmd::space::restart(&ctx, args),
        Command::Cache(args) => cmd::cache::run(&ctx, args),
        Command::Delete(args) => cmd::space::delete(&ctx, args),
        Command::ContentTypes(args) => cmd::content_types::run(&ctx, args),
        Command::Tokens(args) => cmd::admin::own_tokens(&ctx, args),
        Command::Galaxy(args) => cmd::galaxy::run(&ctx, args),
        Command::Spaces(args) => cmd::spaces::run(&ctx, args),
        Command::Integrations(args) => cmd::integrations::run(&ctx, args),
        Command::Source(args) => cmd::integrations::source(&ctx, args),
        Command::Admin(args) => cmd::admin::run(&ctx, args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            ctx.out.failure(&failure);
            ExitCode::from(failure.exit_code())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    /// Each command under `openseat galaxy` and `openseat spaces` and each of
    /// its options is in the command reference, and the reference names no
    /// other.
    #[test]
    fn the_command_reference_has_the_galaxy_commands() {
        for group in ["galaxy", "spaces"] {
            reference_has_all_of(group);
        }
    }

    fn reference_has_all_of(group: &str) {
        use clap::CommandFactory;
        fn walk(command: &clap::Command, name: &str, lines: &mut Vec<String>) {
            if command.has_subcommands() {
                for sub in command.get_subcommands() {
                    walk(sub, &format!("{name} {}", sub.get_name()), lines);
                }
                return;
            }
            let mut options: Vec<_> = command
                .get_arguments()
                .filter_map(|a| a.get_long())
                .map(|long| format!("--{long}"))
                .collect();
            options.sort();
            lines.push(format!("{name}: {}", options.join(" ")));
        }
        let cli = Cli::command();
        let mut real = Vec::new();
        walk(cli.find_subcommand(group).unwrap(), group, &mut real);

        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/cli.md"),
        )
        .unwrap();
        let (_, section) = text.split_once(&format!("### `openseat {group}`")).unwrap();
        let section = section.split("\n### ").next().unwrap();
        let mut written: Vec<String> = section
            .lines()
            .filter_map(|l| l.strip_prefix(&format!("| `{group} ")))
            .map(|rest| {
                let usage = rest.split('`').next().unwrap();
                let words: Vec<_> = usage.split(['<', '[', '(']).collect();
                let mut options: Vec<_> = usage
                    .split(|c: char| !(c.is_ascii_lowercase() || c == '-'))
                    .map(|w| if w == "-y" { "--yes" } else { w })
                    .filter(|w| w.starts_with("--"))
                    .collect();
                options.sort_unstable();
                format!("{group} {}: {}", words[0].trim(), options.join(" "))
            })
            .collect();
        real.sort();
        written.sort();
        assert_eq!(written, real);
    }
    /// The reference names each command under `openseat admin`.
    #[test]
    fn the_command_reference_has_the_admin_commands() {
        use clap::CommandFactory;
        let cli = Cli::command();
        let admin = cli.find_subcommand("admin").unwrap();
        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/cli.md"),
        )
        .unwrap();
        let missing: Vec<_> = admin
            .get_subcommands()
            .map(|c| format!("| `admin {}", c.get_name()))
            .filter(|row| {
                !text
                    .match_indices(row.as_str())
                    .any(|(at, _)| text[at + row.len()..].starts_with([' ', '`']))
            })
            .collect();
        assert_eq!(missing, Vec::<String>::new());
    }
}
