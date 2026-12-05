//! `openseat mail`: whom the runs of a script or a document are mailed
//! to; `openseat account mail on|off`: a user's own switch; and `openseat
//! admin mail test`.

use super::{Ctx, space_name};
use crate::client::Client;
use crate::output::{self, EXIT_FAILED, Failure, Result};
use openseat_types::api::Method;
use openseat_types::api::mail::{
    self, MailQuery, MailSettings, SetMailOff, SetMailSettings, TestMail, TestMailResult, mail_path,
};
use openseat_types::api::users::User;
use openseat_types::id::SpaceName;

#[derive(clap::Args)]
pub struct MailArgs {
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(value_name = "SPACE")]
    space: Option<String>,
    /// Whom a run that succeeded is mailed to: a comma-separated list of
    /// `owner`, `collaborators`, `viewers` and addresses. An empty list
    /// mails nobody.
    #[arg(long, value_name = "LIST", conflicts_with = "clear")]
    on_success: Option<String>,
    /// Whom a run that failed, timed out or was lost is mailed to.
    #[arg(long, value_name = "LIST", conflicts_with = "clear")]
    on_failure: Option<String>,
    /// Mail nobody about this space's runs.
    #[arg(long)]
    clear: bool,
    /// A variant's own settings. A variant without them mails its
    /// failures to the space's on-failure list and its successes to nobody.
    #[arg(long, value_name = "NAME", value_parser = super::variants::parse_variant)]
    variant: Option<String>,
}

#[derive(clap::Args)]
pub struct AccountArgs {
    #[command(subcommand)]
    command: AccountCommand,
}

#[derive(clap::Subcommand)]
enum AccountCommand {
    /// Switch all mail from this Hub to you on or off.
    Mail {
        #[arg(value_name = "on|off", value_parser = ["on", "off"])]
        switch: String,
    },
}

#[derive(clap::Subcommand)]
pub enum AdminMailCommand {
    /// Send one mail now, without the outbox, and print the server's
    /// answer or the error.
    Test {
        /// One plain address.
        address: String,
    },
}

fn older_hub(client: &Client, e: Failure) -> Failure {
    super::integrations::older_hub_for(client, e, "mail")
}

/// `owner, viewers,a@example.com` as its entries; an empty text as none.
fn entries(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn mail(ctx: &Ctx, args: MailArgs) -> Result<()> {
    let space = space_name(args.space.as_deref())?;
    let client = ctx.client()?;
    if args.variant.is_some() {
        super::variants::hub_knows_variants(&client, &space)?;
    }
    let path = format!(
        "{}{}",
        mail_path(&space),
        MailQuery {
            variant: args.variant.clone(),
        }
        .to_query()
    );
    let changing = args.clear || args.on_success.is_some() || args.on_failure.is_some();
    let shown: MailSettings = if changing {
        // A list not given keeps what it was. The revision read goes with
        // the change: a change made meanwhile by someone else is not
        // undone, the Hub answers `conflict.revision`.
        let current: MailSettings = client.get(&path).map_err(|e| older_hub(&client, e))?;
        let (success, failure) = if args.clear {
            (Vec::new(), Vec::new())
        } else {
            (current.on_success, current.on_failure)
        };
        let body = SetMailSettings {
            on_success: args.on_success.as_deref().map_or(success, entries),
            on_failure: args.on_failure.as_deref().map_or(failure, entries),
        };
        match &args.variant {
            // Each variant's revisions count on their own: the tag names it.
            Some(variant) => client.call_tagged(
                Method::Put,
                &path,
                &body,
                mail::variant_if_match(variant, current.revision),
            ),
            None => client.call(Method::Put, &path, &body, Some(current.revision)),
        }
        .map_err(|e| older_hub(&client, e))?
    } else {
        client.get(&path).map_err(|e| older_hub(&client, e))?
    };
    ctx.out.emit(&shown, || {
        print_settings(&space, &shown);
        if let Some(variant) = &args.variant {
            println!("variant:    {}", output::clean(variant));
            if shown.own == Some(true) {
                println!("It has settings of its own; the space's lists do not count for it.");
                if shown.on_failure.is_empty() {
                    println!("Its failures are mailed to nobody.");
                }
            } else {
                println!(
                    "It has no settings of its own: its failures go to the space's on-failure \
                     list, and its successes to nobody."
                );
            }
        }
    });
    Ok(())
}

fn list_text(list: &[String]) -> String {
    if list.is_empty() {
        "nobody".to_owned()
    } else {
        output::clean(&list.join(", "))
    }
}

fn print_settings(space: &SpaceName, shown: &MailSettings) {
    println!("space:      {space}");
    println!("on success: {}", list_text(&shown.on_success));
    println!("on failure: {}", list_text(&shown.on_failure));
    if let Some(by) = &shown.set_by {
        println!("set by:     {}", output::clean(by));
    }
}

pub fn account(ctx: &Ctx, args: AccountArgs) -> Result<()> {
    match args.command {
        AccountCommand::Mail { switch } => {
            let client = ctx.client()?;
            let body = SetMailOff {
                off: switch == "off",
            };
            let user: User = client
                .call(Method::Put, mail::ME.path, &body, None)
                .map_err(|e| older_hub(&client, e))?;
            ctx.out.emit(&user, || {
                if user.mail_off {
                    println!("This Hub sends you no mail now.");
                } else {
                    println!("This Hub mails you again about the runs that name you.");
                }
            });
            Ok(())
        }
    }
}

pub fn admin(ctx: &Ctx, command: AdminMailCommand) -> Result<()> {
    match command {
        AdminMailCommand::Test { address } => {
            let client = ctx.client()?;
            let result: TestMailResult = client
                .call(
                    Method::Post,
                    mail::TEST.path,
                    &TestMail { to: address },
                    None,
                )
                .map_err(|e| older_hub(&client, e))?;
            ctx.out.emit(&result, || {
                if result.accepted {
                    println!(
                        "The server accepted the mail: {}",
                        output::clean(result.answer.as_deref().unwrap_or(""))
                    );
                } else {
                    println!(
                        "The mail was not sent: {}",
                        output::clean(result.error.as_deref().unwrap_or(""))
                    );
                }
            });
            if result.accepted {
                Ok(())
            } else {
                // The Hub answered: the operation failed, exit code 1, not
                // the 4 of a Hub that cannot be reached.
                Err(Failure::RunEnded {
                    code: EXIT_FAILED,
                    message: "error: the mail server did not take the mail".to_owned(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_split_at_commas() {
        assert_eq!(
            entries(" owner, viewers ,a@example.com,"),
            ["owner", "viewers", "a@example.com"]
        );
        assert!(entries("").is_empty());
    }
}
