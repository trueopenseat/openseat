//! The addresses of a space: the one made from its name, its aliases, and
//! its custom domains.

use super::space::{WaitArg, finish_change};
use super::{Ctx, space_name};
use crate::client::{Auth, Payload};
use crate::output::{self, Failure, Result, table};
use openseat_types::api::Method;
use openseat_types::api::addresses::{
    AddAddress, Address, AddressKind, address_path, addresses_path, primary_path,
};
use openseat_types::api::changes::Change;
use openseat_types::api::meta::ContentMode;
use openseat_types::domain::DomainName;
use openseat_types::id::SpaceName;

#[derive(clap::Args)]
pub struct AddressesArgs {
    #[command(subcommand)]
    command: AddressesCommand,
}

#[derive(clap::Subcommand)]
enum AddressesCommand {
    /// List the addresses of a space: the one made from its name, its
    /// aliases, and its custom domains.
    List {
        /// The space; by default the one of openseat.toml in this directory.
        #[arg(value_name = "SPACE")]
        space: Option<String>,
    },
    /// Give a space a further address: an alias, or with --domain a
    /// custom domain. It serves at once.
    Add {
        #[arg(value_name = "SPACE")]
        space: String,
        /// The alias, which follows the rule for space names; with
        /// --domain, a host name such as sales.apps.example.com.
        #[arg(value_name = "NAME")]
        alias: String,
        /// Attach NAME as a custom domain: a host of its own, at which the
        /// space is served at the root.
        #[arg(long)]
        domain: bool,
    },
    /// Take an alias or a custom domain away from a space. It stops
    /// serving at once.
    #[command(alias = "rm")]
    Remove {
        #[arg(value_name = "SPACE")]
        space: String,
        #[arg(value_name = "ADDRESS")]
        alias: String,
    },
    /// Choose the address the space is shown under and its application is
    /// told as OPENSEAT_URL. The instances are replaced.
    SetPrimary {
        #[arg(value_name = "SPACE")]
        space: String,
        /// An alias or a custom domain of the space, or the space's name
        /// to return to the address made from it.
        #[arg(value_name = "ADDRESS")]
        address: String,
        #[command(flatten)]
        wait: WaitArg,
    },
}

/// An alias as it is typed: a name by the rule for space names.
fn address(text: &str) -> Result<SpaceName> {
    text.parse()
        .map_err(|e: openseat_types::id::InvalidId| Failure::usage(e.0))
}

/// Any address as it is typed: a custom domain has a dot, an alias none.
fn any_address(text: &str) -> Result<String> {
    if text.contains('.') {
        return text
            .parse::<DomainName>()
            .map(|name| name.to_string())
            .map_err(|e| Failure::usage(e.0));
    }
    address(text).map(|name| name.to_string())
}

/// What the CERTIFICATE column says of an address.
fn certificate(address: &Address) -> &'static str {
    match address.certificate {
        Some(true) => "yes",
        Some(false) => "no certificate",
        None => "",
    }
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
                            output::clean(a.kind_word()),
                            if a.primary { "yes" } else { "" }.to_owned(),
                            output::clean(&a.url),
                            certificate(a).to_owned(),
                        ]
                    })
                    .collect();
                table(&["ADDRESS", "KIND", "PRIMARY", "URL", "CERTIFICATE"], &rows);
            });
            Ok(())
        }
        AddressesCommand::Add {
            space,
            alias,
            domain: true,
        } => add_domain(ctx, &space, &alias),
        AddressesCommand::Add {
            space,
            alias,
            domain: false,
        } => {
            let name = space_name(Some(&space))?;
            let alias = address(&alias)?;
            let added: Address = ctx.client()?.call(
                Method::Post,
                &addresses_path(&name),
                &AddAddress {
                    value: alias.to_string(),
                    kind: None,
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
            let alias = any_address(&alias)?;
            let client = ctx.client()?;
            client.send(
                Method::Delete,
                &address_path(&name, &alias),
                Payload::Empty,
                None,
                Auth::Token,
            )?;
            let stopped = viewer_tokens_stopped(&client, &name);
            ctx.out.emit(
                &serde_json::json!({
                    "removed": alias.as_str(),
                    "viewer_tokens_stopped": stopped,
                }),
                || {
                    println!("`{alias}` is no longer an address of `{name}`.");
                    if stopped {
                        eprintln!(
                            "note: `{name}` has no custom domain left. In `host` mode the Hub \
                             no longer hands out the tokens of its viewers for the integrations \
                             attached to it for viewers, until it has a custom domain again (or \
                             detach them with `openseat integrations detach`)."
                        );
                    }
                },
            );
            Ok(())
        }
        AddressesCommand::SetPrimary {
            space,
            address: value,
            wait,
        } => {
            let name = space_name(Some(&space))?;
            let value = any_address(&value)?;
            let client = ctx.client()?;
            let change: Change = client.call_empty(Method::Post, &primary_path(&name, &value))?;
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

/// Attaches a custom domain. In `host` mode, the first one takes the space
/// off the content host and becomes its primary address; that is said
/// before the domain is attached.
fn add_domain(ctx: &Ctx, space: &str, text: &str) -> Result<()> {
    let name = space_name(Some(space))?;
    let domain: DomainName = text
        .parse()
        .map_err(|e: openseat_types::domain::InvalidDomain| Failure::usage(e.0))?;
    let client = ctx.client()?;
    if client.meta.content_mode == ContentMode::Host {
        let listed: Vec<Address> = client.get(&addresses_path(&name))?;
        if !listed.iter().any(|a| a.kind == AddressKind::Domain) {
            eprintln!(
                "This server serves spaces on one content host. Once `{name}` has a custom \
                 domain, it is no longer served under /s/{name}/ or at its alias paths there: \
                 those answer 404. `{domain}` becomes its primary address, and its instances \
                 are replaced."
            );
        }
    }
    let added: Address = client.call(
        Method::Post,
        &addresses_path(&name),
        &AddAddress {
            value: domain.to_string(),
            kind: Some(AddressKind::Domain),
        },
        None,
    )?;
    ctx.out.emit(&added, || {
        println!(
            "`{name}` is now also served at {}",
            output::clean(&added.url)
        );
        if added.primary {
            println!("It is the primary address of `{name}`.");
        }
        if added.certificate == Some(false) {
            println!(
                "no certificate: the Hub has no certificate for `{domain}`, so it is not \
                 served yet. The operator lists one in content.certificates and restarts \
                 the Hub."
            );
        }
    });
    Ok(())
}

/// Whether removing an address left a space in `host` mode without a
/// custom domain while an integration is attached to it for viewers: the
/// Hub then refuses their tokens (B12). `false` when it cannot be told.
fn viewer_tokens_stopped(client: &crate::client::Client, name: &SpaceName) -> bool {
    use openseat_types::api::hub_socket::{AttachedAs, Attachment, attachments_path};
    if client.meta.content_mode != ContentMode::Host {
        return false;
    }
    let Ok(addresses) = client.get::<Vec<Address>>(&addresses_path(name)) else {
        return false;
    };
    if addresses.iter().any(|a| a.kind == AddressKind::Domain) {
        return false;
    }
    client
        .get::<Vec<Attachment>>(&attachments_path(name.as_str()))
        .is_ok_and(|list| list.iter().any(|a| a.attached_as == AttachedAs::Viewer))
}
