//! The addresses of a space: the one made from its name, and its aliases.

use super::space::{WaitArg, finish_change};
use super::{Ctx, space_name};
use crate::client::{Auth, Payload};
use crate::output::{self, Failure, Result, table};
use openseat_types::api::Method;
use openseat_types::api::addresses::{
    AddAddress, Address, address_path, addresses_path, primary_path,
};
use openseat_types::api::changes::Change;
use openseat_types::id::SpaceName;

#[derive(clap::Args)]
pub struct AddressesArgs {
    #[command(subcommand)]
    command: AddressesCommand,
}

#[derive(clap::Subcommand)]
enum AddressesCommand {
    /// List the addresses of a space: the one made from its name, and its
    /// aliases.
    List {
        /// The space; by default the one of openseat.toml in this directory.
        #[arg(value_name = "SPACE")]
        space: Option<String>,
    },
    /// Give a space a further address. It serves at once.
    Add {
        #[arg(value_name = "SPACE")]
        space: String,
        /// The alias. It follows the rule for space names.
        #[arg(value_name = "ALIAS")]
        alias: String,
    },
    /// Take an alias away from a space. It stops serving at once.
    #[command(alias = "rm")]
    Remove {
        #[arg(value_name = "SPACE")]
        space: String,
        #[arg(value_name = "ALIAS")]
        alias: String,
    },
    /// Choose the address the space is shown under and its application is
    /// told as OPENSEAT_URL. The instances are replaced.
    SetPrimary {
        #[arg(value_name = "SPACE")]
        space: String,
        /// An alias of the space, or the space's name to return to the
        /// address made from it.
        #[arg(value_name = "ADDRESS")]
        address: String,
        #[command(flatten)]
        wait: WaitArg,
    },
}

/// An address as it is typed: a name by the rule for space names.
fn address(text: &str) -> Result<SpaceName> {
    text.parse()
        .map_err(|e: openseat_types::id::InvalidId| Failure::usage(e.0))
}

pub fn run(ctx: &Ctx, args: AddressesArgs) -> Result<()> {
    match args.command {
        AddressesCommand::List { space } => {
            let name = space_name(space.as_deref())?;
            let listed: Vec<Address> = ctx.client()?.get(&addresses_path(&name))?;
            ctx.out.emit(&listed, || {
                let rows: Vec<_> = listed
                    .iter()
                    .map(|a| {
                        vec![
                            output::clean(&a.value),
                            a.kind.as_str().to_owned(),
                            if a.primary { "yes" } else { "" }.to_owned(),
                            output::clean(&a.url),
                        ]
                    })
                    .collect();
                table(&["ADDRESS", "KIND", "PRIMARY", "URL"], &rows);
            });
            Ok(())
        }
        AddressesCommand::Add { space, alias } => {
            let name = space_name(Some(&space))?;
            let alias = address(&alias)?;
            let added: Address = ctx.client()?.call(
                Method::Post,
                &addresses_path(&name),
                &AddAddress {
                    value: alias.to_string(),
                },
                None,
            )?;
            ctx.out.emit(&added, || {
                println!(
                    "`{name}` is now also served at {}",
                    output::clean(&added.url)
                );
            });
            Ok(())
        }
        AddressesCommand::Remove { space, alias } => {
            let name = space_name(Some(&space))?;
            let alias = address(&alias)?;
            ctx.client()?.send(
                Method::Delete,
                &address_path(&name, alias.as_str()),
                Payload::Empty,
                None,
                Auth::Token,
            )?;
            ctx.out
                .emit(&serde_json::json!({ "removed": alias.as_str() }), || {
                    println!("`{alias}` is no longer an address of `{name}`.");
                });
            Ok(())
        }
        AddressesCommand::SetPrimary {
            space,
            address: value,
            wait,
        } => {
            let name = space_name(Some(&space))?;
            let value = address(&value)?;
            let client = ctx.client()?;
            let change: Change =
                client.call_empty(Method::Post, &primary_path(&name, value.as_str()))?;
            finish_change(
                ctx,
                &client,
                change,
                &wait,
                &format!(
                    "`{value}` is the primary address of `{name}`; the instances were replaced."
                ),
            )
        }
    }
}
