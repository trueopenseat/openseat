//! `admin integrations`, `integrations` and `source` (stage 2b).

use super::{Ctx, parse_word, space_name};
use crate::client::{Auth, Client, Payload};
use crate::output::{self, Failure, Result, table};
use openseat_types::api::Method;
use openseat_types::api::hub_socket::{
    self as hub, Attach, AttachedAs, Attachment, Grant, HANDED_OUT_SENTENCE, OwnerApproval,
};
use openseat_types::api::integrations::{
    self, ACCOUNT_PAGE_PATH, Connection, CreateIntegration, DiscoverIntegration,
    DiscoveredIntegration, Integration, IntegrationKind, Sensitive, Template, UpdateIntegration,
    disconnect_mine_path, disconnect_user_path, integration_path,
};
use openseat_types::api::sources::{SetSource, Source, source_path, unfollow_path};
use openseat_types::error::ErrorCode;
use std::path::{Path, PathBuf};

// Parsed once per run: the size of the largest variant costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(clap::Subcommand)]
pub enum AdminIntegrationsCommand {
    /// List the integrations, with how many users are connected.
    List,
    /// Show one integration and the redirect address to register.
    Show { name: String },
    /// Register an OAuth client of an external service. Prints the
    /// redirect address to register at the service.
    Create {
        name: String,
        /// github, gitlab or oauth2.
        #[arg(long, value_parser = parse_word::<Template>)]
        template: Template,
        /// user (the default), or service for an oauth2 client of its own.
        #[arg(long, value_parser = parse_word::<IntegrationKind>, default_value = "user")]
        kind: IntegrationKind,
        /// The name shown on pages; by default the name.
        #[arg(long)]
        display_name: Option<String>,
        /// gitlab: the server's https address.
        #[arg(long)]
        base_url: Option<String>,
        /// oauth2: the service's issuer, or the address of its metadata
        /// document. The Hub reads it and the answer fills every address
        /// and field flag you did not give; nothing of it is stored.
        #[arg(long, value_name = "URL")]
        discover: Option<String>,
        /// oauth2: where users authorize.
        #[arg(long)]
        authorize_url: Option<String>,
        /// oauth2: the token endpoint.
        #[arg(long)]
        token_url: Option<String>,
        /// oauth2: where the account is read.
        #[arg(long)]
        userinfo_url: Option<String>,
        /// oauth2: where tokens are revoked, if the service offers it.
        #[arg(long)]
        revoke_url: Option<String>,
        /// oauth2: the field of the account's unchanging id (default `sub`).
        #[arg(long)]
        account_id_field: Option<String>,
        /// oauth2: the field of the account's name.
        #[arg(long)]
        account_name_field: Option<String>,
        #[arg(long)]
        client_id: String,
        /// A file holding the client secret, which is never typed on a
        /// command line. `-` reads standard input.
        #[arg(long, value_name = "FILE")]
        client_secret_file: PathBuf,
        /// A scope every connection asks for; repeat for more.
        #[arg(long = "scope", value_name = "SCOPE")]
        scopes: Vec<String>,
        /// With `--discover`: take what the service names without asking.
        /// Without it the addresses found are shown and you are asked.
        #[arg(long)]
        yes: bool,
    },
    /// Change the display name, the client secret or the scopes. New
    /// scopes make every user connect again.
    Update {
        name: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long, value_name = "FILE")]
        client_secret_file: Option<PathBuf>,
        /// The new scopes, all of them; repeat for more.
        #[arg(long = "scope", value_name = "SCOPE")]
        scopes: Vec<String>,
        /// Ask for no scope at all.
        #[arg(long, conflicts_with = "scopes")]
        no_scopes: bool,
    },
    /// Remove an integration with its connections and sources; the
    /// service is asked to revoke each token.
    Delete {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    /// Remove a user's connection.
    Disconnect { user: String, integration: String },
}

#[derive(clap::Args)]
pub struct IntegrationsArgs {
    #[command(subcommand)]
    command: IntegrationsCommand,
}

#[derive(clap::Subcommand)]
enum IntegrationsCommand {
    /// The integrations, and your connections to them.
    List,
    /// Print the address of the page where you connect, in a browser.
    Connect { integration: String },
    /// Remove your connection; the service is asked to revoke its tokens.
    Disconnect { integration: String },
    /// The spaces you agreed may use your accounts; `--withdraw` ends one.
    Grants {
        /// The id of a grant to withdraw.
        #[arg(long, value_name = "ID")]
        withdraw: Option<String>,
    },
    /// Attach an integration to a space: `viewer` (the application gets
    /// the token of the viewer it serves, once they agree), `service` (the
    /// integration's own token; administrators only) or `owner` (a job
    /// gets its owner's token). Needs a sign-in with `openseat login`
    /// within the last 15 minutes.
    ///
    /// For `owner`, shows the space's current state, what differs from what
    /// you approved and who changed it, and asks first. The Hub refuses if
    /// the state changed meanwhile. Attaching approves that state only if
    /// nothing was ever approved for the space; otherwise use `approve`.
    Attach {
        space: String,
        integration: String,
        #[arg(long = "as", value_name = "viewer|service|owner", value_parser = parse_attached_as)]
        attached_as: AttachedAs,
        /// For `owner`: attach without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Detach an integration from a space; viewers' grants for it lapse.
    Detach { space: String, integration: String },
    /// Approve the space's current state, so that its runs get your token
    /// again after someone else changed it. Owner only; needs a recent
    /// sign-in.
    ///
    /// Shows what differs from what you approved, and who changed it, and
    /// asks before it approves. The Hub refuses if the state changed again
    /// meanwhile.
    Approve {
        space: String,
        /// Approve without asking.
        #[arg(long)]
        yes: bool,
    },
    /// The integrations attached to a space.
    Attached { space: String },
}

fn parse_attached_as(text: &str) -> std::result::Result<AttachedAs, String> {
    AttachedAs::parse(text).ok_or_else(|| "expected `viewer`, `service` or `owner`".to_owned())
}

#[derive(clap::Args)]
pub struct SourceArgs {
    #[command(subcommand)]
    command: SourceCommand,
}

#[derive(clap::Subcommand)]
enum SourceCommand {
    /// Show the space's Git source.
    Show {
        #[arg(short, long, value_name = "NAME")]
        space: Option<String>,
    },
    /// Set the space's Git source. Needs a sign-in with `openseat login`
    /// within the last 15 minutes, and your connection to the integration.
    Set {
        #[arg(short, long, value_name = "NAME")]
        space: Option<String>,
        /// The GitHub or GitLab integration.
        #[arg(long)]
        integration: String,
        /// `owner/name` on GitHub, `group/project` on GitLab.
        #[arg(long)]
        repository: String,
        /// A branch or a tag: a branch of that name is looked for first.
        #[arg(long = "ref", value_name = "REF")]
        git_ref: String,
        /// The directory of the project in the repository.
        #[arg(long, default_value = ".")]
        path: String,
        /// Deploy, with your account, whenever the ref moves. Whoever can
        /// push to it can then deploy the space. Setting the source without
        /// it turns following off.
        #[arg(long)]
        follow: bool,
    },
    /// Turn following off. Any collaborator may.
    Unfollow {
        #[arg(short, long, value_name = "NAME")]
        space: Option<String>,
    },
    /// Remove the space's Git source.
    Clear {
        #[arg(short, long, value_name = "NAME")]
        space: Option<String>,
    },
}

fn read_secret(path: &Path) -> Result<Sensitive> {
    let text = if path == Path::new("-") {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
            .map_err(|e| Failure::usage(format!("cannot read standard input: {e}")))?;
        text
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| Failure::usage(format!("cannot read {}: {e}", path.display())))?
    };
    let text = text.trim_end_matches(['\n', '\r']).to_owned();
    if text.is_empty() {
        return Err(Failure::usage(format!("{} is empty", path.display())));
    }
    Ok(Sensitive::new(text))
}

/// The host (and port) of an https address, in lower case.
fn authority(address: &str) -> Option<String> {
    let rest = address.strip_prefix("https://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = rest[..end].rsplit('@').next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// What the Hub read from the service, for the administrator to check, and
/// a warning for each address on another host than the issuer's.
fn discovered_lines(found: &DiscoveredIntegration) -> Vec<String> {
    let mut lines = vec![format!(
        "The service {} names:",
        output::clean(&found.issuer)
    )];
    let mut add = |label: &str, value: Option<&str>| {
        if let Some(value) = value {
            lines.push(format!("  {label:<19}{}", output::clean(value)));
        }
    };
    add("authorize address", Some(&found.authorize_url));
    add("token address", Some(&found.token_url));
    add("user-info address", found.userinfo_url.as_deref());
    add("revoke address", found.revoke_url.as_deref());
    add("account id field", found.account_id_field.as_deref());
    add("account name field", found.account_name_field.as_deref());
    if !found.scopes_supported.is_empty() {
        lines.push(format!(
            "  offered scopes     {}",
            output::clean(&found.scopes_supported.join(" "))
        ));
    }
    let issuer = authority(&found.issuer);
    for (label, address) in [
        ("authorize", Some(&found.authorize_url)),
        ("token", Some(&found.token_url)),
        ("user-info", found.userinfo_url.as_ref()),
        ("revoke", found.revoke_url.as_ref()),
    ] {
        if let Some(address) = address
            && authority(address) != issuer
        {
            lines.push(format!(
                "Warning: the {label} address is on another host than the issuer's. Users \
                 will be sent there to sign in, and the Hub will send it the client secret."
            ));
        }
    }
    lines
}

fn print_integration(i: &Integration) {
    println!("integration:  {}", output::clean(&i.name));
    println!("display name: {}", output::clean(&i.display_name));
    println!("template:     {}", i.template.as_str());
    println!("kind:         {}", i.kind.as_str());
    if let Some(base) = &i.base_url {
        println!("base url:     {}", output::clean(base));
    }
    if let Some(e) = &i.endpoints {
        println!("authorize:    {}", output::clean(&e.authorize_url));
        println!("token:        {}", output::clean(&e.token_url));
    }
    println!("client id:    {}", output::clean(&i.client_id));
    println!("scopes:       {}", output::clean(&i.scopes.join(" ")));
    if let Some(n) = i.connections {
        println!("connections:  {n}");
    }
    if i.kind == IntegrationKind::User {
        println!("redirect address to register at the service:");
        println!("  {}", output::clean(&i.redirect_uri));
    }
}

pub fn admin(ctx: &Ctx, command: AdminIntegrationsCommand) -> Result<()> {
    // The secret of a new integration is read first: a missing file is
    // known before the Hub is asked anything, discovery included.
    let mut new_secret = match &command {
        AdminIntegrationsCommand::Create {
            client_secret_file, ..
        } => Some(read_secret(client_secret_file)?),
        _ => None,
    };
    let client = ctx.client()?;
    let shown: Integration = match command {
        AdminIntegrationsCommand::List => {
            let list: Vec<Integration> = client.get(integrations::LIST.path)?;
            ctx.out.emit(&list, || {
                let rows: Vec<_> = list
                    .iter()
                    .map(|i| {
                        vec![
                            i.name.clone(),
                            i.template.as_str().to_owned(),
                            i.kind.as_str().to_owned(),
                            i.connections.map(|n| n.to_string()).unwrap_or_default(),
                        ]
                    })
                    .collect();
                table(&["NAME", "TEMPLATE", "KIND", "CONNECTIONS"], &rows);
            });
            return Ok(());
        }
        AdminIntegrationsCommand::Show { name } => client.get(&integration_path(&name))?,
        AdminIntegrationsCommand::Create {
            name,
            template,
            kind,
            display_name,
            base_url,
            discover,
            mut authorize_url,
            mut token_url,
            mut userinfo_url,
            mut revoke_url,
            mut account_id_field,
            mut account_name_field,
            client_id,
            client_secret_file,
            scopes,
            yes,
        } => {
            let client_secret = new_secret
                .take()
                .ok_or_else(|| Failure::usage("the client secret was not read"))?;
            if let Some(url) = discover {
                if template != Template::Oauth2 {
                    return Err(Failure::usage("`--discover` is for `--template oauth2`"));
                }
                let found: DiscoveredIntegration = client.get(&format!(
                    "{}{}",
                    integrations::DISCOVER.path,
                    DiscoverIntegration { url }.to_query()
                ))?;
                for line in discovered_lines(&found) {
                    eprintln!("{line}");
                }
                let secret_on_stdin = client_secret_file == Path::new("-");
                if !yes {
                    if secret_on_stdin || !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        return Err(Failure::usage(
                            "the addresses above come from the service and nothing was created; \
                             check them and run the command again with --yes",
                        ));
                    }
                    if !output::confirm("Create the integration with these addresses?") {
                        return Err(Failure::usage("not confirmed; nothing was created"));
                    }
                }
                authorize_url.get_or_insert(found.authorize_url);
                token_url.get_or_insert(found.token_url);
                if userinfo_url.is_none() {
                    userinfo_url = found.userinfo_url;
                }
                if revoke_url.is_none() {
                    revoke_url = found.revoke_url;
                }
                if account_id_field.is_none() {
                    account_id_field = found.account_id_field;
                }
                if account_name_field.is_none() {
                    account_name_field = found.account_name_field;
                }
            }
            client.call(
                Method::Post,
                integrations::CREATE.path,
                &CreateIntegration {
                    name,
                    display_name,
                    template,
                    kind,
                    base_url,
                    authorize_url,
                    token_url,
                    userinfo_url,
                    revoke_url,
                    account_id_field,
                    account_name_field,
                    client_id,
                    client_secret,
                    scopes,
                },
                None,
            )?
        }
        AdminIntegrationsCommand::Update {
            name,
            display_name,
            client_secret_file,
            scopes,
            no_scopes,
        } => {
            let scopes = if no_scopes {
                Some(Vec::new())
            } else if scopes.is_empty() {
                None
            } else {
                Some(scopes)
            };
            let changes_scopes = scopes.is_some();
            let body = UpdateIntegration {
                display_name,
                client_secret: client_secret_file.as_deref().map(read_secret).transpose()?,
                scopes,
            };
            let updated: Integration =
                client.call(Method::Patch, &integration_path(&name), &body, None)?;
            if changes_scopes && !ctx.out.json {
                eprintln!(
                    "If the scopes changed, every connected user must connect again on the \
                     account page."
                );
            }
            updated
        }
        AdminIntegrationsCommand::Delete { name, yes } => {
            if !yes
                && !output::confirm(&format!(
                    "Remove the integration `{name}`, every connection to it and every source \
                     that uses it?"
                ))
            {
                return Err(Failure::usage("not confirmed; nothing was removed"));
            }
            client.send(
                Method::Delete,
                &integration_path(&name),
                Payload::Empty,
                None,
                Auth::Token,
            )?;
            ctx.out.emit(&serde_json::json!({ "deleted": name }), || {
                println!("Removed the integration {name}.");
            });
            return Ok(());
        }
        AdminIntegrationsCommand::Disconnect { user, integration } => {
            client.send(
                Method::Delete,
                &disconnect_user_path(&user, &integration),
                Payload::Empty,
                None,
                Auth::Token,
            )?;
            ctx.out.emit(
                &serde_json::json!({ "disconnected": user, "integration": integration }),
                || println!("Removed the connection of {user} to {integration}."),
            );
            return Ok(());
        }
    };
    ctx.out.emit(&shown, || print_integration(&shown));
    Ok(())
}

pub fn run(ctx: &Ctx, args: IntegrationsArgs) -> Result<()> {
    let client = ctx.client()?;
    match args.command {
        IntegrationsCommand::List => {
            let list: Vec<Integration> = client.get(integrations::LIST.path)?;
            let mine: Vec<Connection> = client.get(integrations::MY_CONNECTIONS.path)?;
            let value = serde_json::json!({ "integrations": list, "connections": mine });
            ctx.out.emit(&value, || {
                let rows: Vec<_> = list
                    .iter()
                    .filter(|i| i.kind == IntegrationKind::User)
                    .map(|i| {
                        let c = mine.iter().find(|c| c.integration == i.name);
                        vec![
                            i.name.clone(),
                            output::clean(&i.display_name),
                            c.map(|c| output::clean(&c.account)).unwrap_or_default(),
                            c.map_or("not connected", |c| c.state.as_str()).to_owned(),
                        ]
                    })
                    .collect();
                table(&["NAME", "SERVICE", "ACCOUNT", "STATE"], &rows);
            });
        }
        IntegrationsCommand::Connect { integration } => {
            let url = format!("{}{ACCOUNT_PAGE_PATH}", client.server.trim_end_matches('/'));
            ctx.out.emit(
                &serde_json::json!({ "integration": integration, "url": url }),
                || {
                    println!(
                        "Connecting is done in a browser. Open this page, signed in to the Hub, \
                         and choose Connect under `{integration}`:"
                    );
                    println!("  {url}");
                },
            );
        }
        IntegrationsCommand::Disconnect { integration } => {
            client.send(
                Method::Delete,
                &disconnect_mine_path(&integration),
                Payload::Empty,
                None,
                Auth::Token,
            )?;
            ctx.out
                .emit(&serde_json::json!({ "disconnected": integration }), || {
                    println!("Removed your connection to {integration}.")
                });
        }
        IntegrationsCommand::Grants { withdraw: Some(id) } => {
            client.send(
                Method::Delete,
                &hub::withdraw_grant_path(&id),
                Payload::Empty,
                None,
                Auth::Token,
            )?;
            ctx.out.emit(&serde_json::json!({ "withdrawn": id }), || {
                println!("Withdrawn. {HANDED_OUT_SENTENCE}");
            });
        }
        IntegrationsCommand::Grants { withdraw: None } => {
            let list: Vec<Grant> = client.get(hub::MY_GRANTS.path)?;
            ctx.out.emit(&list, || {
                let rows: Vec<_> = list
                    .iter()
                    .map(|g| {
                        vec![
                            g.id.clone(),
                            g.space.clone(),
                            output::clean(&g.owner),
                            g.integration.clone(),
                            output::clean(&g.account),
                            g.last_used_at.map(|t| t.to_string()).unwrap_or_default(),
                        ]
                    })
                    .collect();
                table(
                    &[
                        "ID",
                        "SPACE",
                        "OWNER",
                        "INTEGRATION",
                        "ACCOUNT",
                        "LAST USED",
                    ],
                    &rows,
                );
            });
        }
        IntegrationsCommand::Attach {
            space,
            integration,
            attached_as,
            yes,
        } => {
            let state = if attached_as == AttachedAs::Owner {
                let seen = owner_state(&client, &space)?;
                if !ctx.out.json {
                    show_state(&space, &seen);
                }
                if !yes
                    && !output::confirm(&format!(
                        "Attach {integration} to `{space}` as yours, so that its runs get your \
                         token while this state is approved?"
                    ))
                {
                    return Err(Failure::usage("not confirmed; nothing was attached"));
                }
                Some(seen.current_state)
            } else {
                None
            };
            let attached: Attachment = client.call(
                Method::Put,
                &hub::attach_path(&space, &integration),
                &Attach { attached_as, state },
                None,
            )?;
            ctx.out.emit(&attached, || {
                println!("Attached {integration} to space `{space}` as {attached_as}.");
            });
        }
        IntegrationsCommand::Detach { space, integration } => {
            client.send(
                Method::Delete,
                &hub::attach_path(&space, &integration),
                Payload::Empty,
                None,
                Auth::Token,
            )?;
            ctx.out.emit(
                &serde_json::json!({ "detached": integration, "space": space }),
                || println!("Detached {integration} from space `{space}`."),
            );
        }
        IntegrationsCommand::Approve { space, yes } => {
            let seen = owner_state(&client, &space)?;
            if !ctx.out.json {
                show_state(&space, &seen);
            }
            if !yes
                && !seen.changed.is_empty()
                && !output::confirm(&format!(
                    "Approve this state, so that the runs of `{space}` get your token?"
                ))
            {
                return Err(Failure::usage("not confirmed; nothing was approved"));
            }
            let approval: OwnerApproval = client.call(
                Method::Post,
                &hub::approve_path(&space),
                &hub::Approve {
                    state: seen.current_state.clone(),
                },
                None,
            )?;
            ctx.out.emit(&approval, || {
                let on = approval
                    .backend
                    .as_deref()
                    .map(|b| format!(" on backend `{}`", output::clean(b)))
                    .unwrap_or_default();
                println!(
                    "Approved the current state of space `{space}`{on} ({}).",
                    approval.current_state
                );
            });
        }
        IntegrationsCommand::Attached { space } => {
            let list: Vec<Attachment> = client.get(&hub::attachments_path(&space))?;
            ctx.out.emit(&list, || {
                let rows: Vec<_> = list
                    .iter()
                    .map(|a| {
                        vec![
                            a.integration.clone(),
                            a.attached_as.to_string(),
                            output::clean(&a.attached_by),
                        ]
                    })
                    .collect();
                table(&["INTEGRATION", "AS", "ATTACHED BY"], &rows);
            });
        }
    }
    Ok(())
}

/// The owner's approval of a space, as `GET /spaces/{name}` shows it to
/// its owner.
fn owner_state(client: &Client, space: &str) -> Result<OwnerApproval> {
    let name = space_name(Some(space))?;
    let shown: openseat_types::api::spaces::Space =
        client.get(&openseat_types::api::spaces::space_path(&name))?;
    shown.owner_approval.ok_or_else(|| {
        Failure::usage(format!(
            "only the owner of space `{space}` can approve its state or attach their token to it"
        ))
    })
}

/// Shows the space's state and what differs from what the owner approved,
/// with who changed it, on standard error.
fn show_state(space: &str, seen: &OwnerApproval) {
    for line in state_lines(space, seen) {
        eprintln!("{line}");
    }
}

fn state_lines(space: &str, seen: &OwnerApproval) -> Vec<String> {
    let mut lines = Vec::new();
    match &seen.backend {
        Some(backend) => {
            lines.push(format!(
                "The state of space `{space}` (its version, settings, secrets and backend) is {}.",
                seen.current_state
            ));
            let mut on = format!("It runs on backend `{}`", output::clean(backend));
            if seen.backend_unprotected {
                on.push_str(
                    ", which is unprotected: no external token is given to content there, \
                     approved or not",
                );
            }
            on.push('.');
            lines.push(on);
        }
        // A Hub before stage 4, or a space that has no backend yet.
        None => {
            lines.push(format!(
                "The state of space `{space}` (its version, settings and secrets) is {}.",
                seen.current_state
            ));
            // A Hub of stage 4 says so for a space on no backend yet too:
            // the default backend, where it will run, is unprotected.
            if seen.backend_unprotected {
                lines.push(
                    "Its backend is unprotected: no external token is given to content there, \
                     approved or not."
                        .to_owned(),
                );
            }
        }
    }
    if seen.changed.is_empty() {
        lines.push("It is the one you approved.".to_owned());
        return lines;
    }
    lines.push("It differs from what you approved:".to_owned());
    for c in &seen.changed {
        let by =
            c.by.as_deref()
                .map_or_else(|| "someone".to_owned(), output::clean);
        let at = c.at.map(|t| format!(" at {t}")).unwrap_or_default();
        let what = match (c.version, c.names.is_empty()) {
            (Some(number), _) => format!("; version {number} is active"),
            (None, false) => {
                let names: Vec<String> = c.names.iter().map(|n| output::clean(n)).collect();
                format!(": {}", names.join(", "))
            }
            (None, true) if c.part == "backend" => {
                let now = seen
                    .backend
                    .as_deref()
                    .map_or_else(|| "none".to_owned(), |b| format!("`{}`", output::clean(b)));
                match &c.approved_backend {
                    Some(approved) => format!(
                        "; you approved backend `{}`, it is on {now}",
                        output::clean(approved)
                    ),
                    None => format!("; you approved no backend, it is on {now}"),
                }
            }
            (None, true) => String::new(),
        };
        lines.push(format!("  {}: changed by {by}{at}{what}", c.part));
    }
    lines
}

/// A Hub older than this CLI has no route for a space's source: say so,
/// rather than that nothing was found.
pub fn older_hub(client: &Client, e: Failure) -> Failure {
    older_hub_for(client, e, "Git sources")
}

/// A Hub older than `what` answers that it has nothing at the address.
pub fn older_hub_for(client: &Client, e: Failure, what: &str) -> Failure {
    match &e {
        Failure::Api(body)
            if body.code == ErrorCode::RequestNotFound
                && body
                    .message
                    .starts_with("The Hub has nothing at this address") =>
        {
            Failure::unreachable(format!(
                "the Hub at {} (version {}) does not know {what}: it is older than this \
                 CLI. Upgrade the Hub, or use the CLI release that matches it.",
                client.server,
                output::clean(&client.meta.server_version)
            ))
        }
        _ => e,
    }
}

fn print_source(source: &Source) {
    println!("integration: {}", output::clean(&source.integration));
    println!("repository:  {}", output::clean(&source.repository));
    println!("ref:         {}", output::clean(&source.git_ref));
    println!("path:        {}", output::clean(&source.path));
    println!(
        "set by:      {} at {}",
        output::clean(&source.set_by),
        source.set_at
    );
    if source.follow {
        println!(
            "follows:     yes, deploying as {} when the ref moves",
            output::clean(&source.set_by)
        );
    } else if let Some(reason) = source.stopped_reason {
        println!(
            "follows:     no, stopped ({}): {}",
            reason.as_str(),
            reason.explain()
        );
    }
    if let Some(commit) = &source.tried_commit {
        let given_up = if source.tried_given_up {
            ", not tried again"
        } else {
            ""
        };
        println!(
            "last tried:  {} ({} {}){given_up}",
            output::clean(commit),
            source.tries,
            if source.tries == 1 { "try" } else { "tries" }
        );
    }
}

pub fn source(ctx: &Ctx, args: SourceArgs) -> Result<()> {
    let client = ctx.client()?;
    match args.command {
        SourceCommand::Show { space } => {
            let space = space_name(space.as_deref())?;
            let source: Source = client
                .get(&source_path(&space))
                .map_err(|e| older_hub(&client, e))?;
            ctx.out.emit(&source, || print_source(&source));
        }
        SourceCommand::Set {
            space,
            integration,
            repository,
            git_ref,
            path,
            follow,
        } => {
            let space = space_name(space.as_deref())?;
            let source: Source = client
                .call(
                    Method::Put,
                    &source_path(&space),
                    &SetSource {
                        integration,
                        repository,
                        git_ref,
                        path,
                        follow,
                    },
                    None,
                )
                .map_err(|e| older_hub(&client, e))?;
            ctx.out.emit(&source, || {
                print_source(&source);
                if !follow {
                    println!("Deploy it with `openseat deploy --from-source`.");
                }
            });
        }
        SourceCommand::Unfollow { space } => {
            let space = space_name(space.as_deref())?;
            let source: Source = client
                .call_empty(Method::Delete, &unfollow_path(&space))
                .map_err(|e| older_hub(&client, e))?;
            ctx.out.emit(&source, || {
                println!("Space `{space}` does not follow its source now.");
            });
        }
        SourceCommand::Clear { space } => {
            let space = space_name(space.as_deref())?;
            client
                .send(
                    Method::Delete,
                    &source_path(&space),
                    Payload::Empty,
                    None,
                    Auth::Token,
                )
                .map_err(|e| older_hub(&client, e))?;
            ctx.out
                .emit(&serde_json::json!({ "cleared": space.as_str() }), || {
                    println!("Space `{space}` has no Git source now.");
                });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::Error;

    fn found() -> DiscoveredIntegration {
        DiscoveredIntegration {
            issuer: "https://id.example.com/realms/x".to_owned(),
            authorize_url: "https://id.example.com/a".to_owned(),
            token_url: "https://id.example.com/t".to_owned(),
            userinfo_url: None,
            revoke_url: None,
            account_id_field: Some("sub".to_owned()),
            account_name_field: None,
            scopes_supported: vec!["openid".to_owned()],
            client_credentials: false,
        }
    }

    #[test]
    fn the_discovered_addresses_are_listed_and_another_host_is_warned_about() {
        let mut one = found();
        one.token_url = "https://ID.example.com/t".to_owned();
        let lines = discovered_lines(&one);
        assert!(
            lines.iter().any(|l| l.contains("token address")),
            "{lines:?}"
        );
        assert!(lines.iter().all(|l| !l.starts_with("Warning")), "{lines:?}");
        one.token_url = "https://other.example.com/t".to_owned();
        one.revoke_url = Some("https://id.example.com:8443/r".to_owned());
        let lines = discovered_lines(&one);
        let warned: Vec<_> = lines.iter().filter(|l| l.starts_with("Warning")).collect();
        assert_eq!(warned.len(), 2, "{lines:?}");
        assert!(warned[0].contains("token"), "{warned:?}");
        assert!(warned[1].contains("revoke"), "{warned:?}");
        assert_eq!(
            authority("https://u@Host.example.com:8/x?y"),
            Some("host.example.com:8".to_owned())
        );
    }

    #[test]
    fn a_hub_without_the_route_of_sources_is_named_as_older() {
        let client = Client::offline("https://hub.example.com", "2.1.0");
        let unrouted = Failure::from(Error::new(
            ErrorCode::RequestNotFound,
            "The Hub has nothing at this address. The API is under /api/v1.",
        ));
        match older_hub(&client, unrouted) {
            Failure::Unreachable(text) => {
                assert!(text.contains("older than this CLI"), "{text}");
                assert!(text.contains("2.1.0"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        // A space that does not exist stays what it is.
        let missing = Failure::from(Error::new(
            ErrorCode::RequestNotFound,
            "There is no space `x`, or you may not see it.",
        ));
        assert!(matches!(older_hub(&client, missing), Failure::Api(_)));
    }

    fn approval(backend: Option<&str>) -> OwnerApproval {
        OwnerApproval {
            approved: true,
            approved_state: Some("s1".into()),
            current_state: "s1".into(),
            changed: Vec::new(),
            backend: backend.map(str::to_owned),
            backend_unprotected: false,
        }
    }

    #[test]
    fn the_state_shown_names_the_backend_to_be_approved() {
        // A Hub before stage 4 names no backend: shown as before.
        assert_eq!(
            state_lines("nightly", &approval(None)),
            [
                "The state of space `nightly` (its version, settings and secrets) is s1.",
                "It is the one you approved.",
            ]
        );
        // A space on no backend yet, whose default backend is unprotected.
        let mut waiting = approval(None);
        waiting.backend_unprotected = true;
        assert_eq!(
            state_lines("nightly", &waiting)[1],
            "Its backend is unprotected: no external token is given to content there, approved \
             or not."
        );
        let mut moved = approval(Some("b"));
        moved.approved = false;
        moved.backend_unprotected = true;
        moved
            .changed
            .push(openseat_types::api::hub_socket::StateChange {
                part: "backend".into(),
                by: Some("admin".into()),
                at: None,
                version: None,
                names: Vec::new(),
                approved_backend: Some("a".into()),
            });
        let lines = state_lines("nightly", &moved);
        assert_eq!(
            lines[0],
            "The state of space `nightly` (its version, settings, secrets and backend) is s1."
        );
        assert!(
            lines[1].starts_with("It runs on backend `b`, which is unprotected"),
            "{lines:?}"
        );
        assert_eq!(
            lines[3],
            "  backend: changed by admin; you approved backend `a`, it is on `b`"
        );
        moved.changed[0].approved_backend = None;
        assert_eq!(
            state_lines("nightly", &moved)[3],
            "  backend: changed by admin; you approved no backend, it is on `b`"
        );
    }
}
