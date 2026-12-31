//! `admin users`, `admin groups`, `admin tokens`, `admin status`,
//! `admin binaries`, `admin backends`, `admin rebuild` and `admin rebuilds`, and `tokens`
//! for a user's own tokens.

use super::Ctx;
use crate::client::{Auth, Client, Payload};
use crate::output::{self, Failure, Result, opt, table, word};
use openseat_types::api::admin::{self, AdminStatus, UploadedProgram};
use openseat_types::api::backends::{self, BackendInfo, BackendState, SetBackendState};
use openseat_types::api::galaxies::OwnerlessGalaxies;
use openseat_types::api::groups::{self, Group, GroupBody, group_path};
use openseat_types::api::identities::{Identity, LinkIdentity, identities_path, identity_path};
use openseat_types::api::images::{ImageIdInfo, ImageInfo};
use openseat_types::api::nodes::{NodeLikeness, NodeState};
use openseat_types::api::rebuilds::{
    self, Rebuild, RebuildRequest, RebuildSpaceState, RebuildState, cancel_path, rebuild_path,
};
use openseat_types::api::tokens::{
    self, CreateToken, ScopeEntry, Token, TokenForm, TokenListQuery, TokenScope, TokenShown,
    token_path,
};
use openseat_types::api::users::{self, CreateUser, UpdateUser, User, UserListQuery, user_path};
use openseat_types::api::versions::Program;
use openseat_types::api::{Method, Page, PageQuery, Timestamp};
use openseat_types::error::ErrorCode;
use openseat_types::id::{RebuildId, SpaceName, TokenId};
use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(clap::Args)]
pub struct AdminArgs {
    #[command(subcommand)]
    command: AdminCommand,
}

#[derive(clap::Subcommand)]
enum AdminCommand {
    /// Accounts.
    Users {
        #[command(subcommand)]
        command: UsersCommand,
    },
    /// Groups of users.
    Groups {
        #[command(subcommand)]
        command: GroupsCommand,
    },
    /// Roles: the permissions a server, a space or a galaxy role holds.
    Roles {
        #[command(subcommand)]
        command: super::roles::RolesCommand,
    },
    /// Galaxies: how much each may have.
    Galaxies {
        #[command(subcommand)]
        command: super::galaxy::AdminGalaxiesCommand,
    },
    /// Tokens of any user.
    Tokens {
        #[command(subcommand)]
        command: TokensCommand,
    },
    /// The node, backend, protections, database, versions and host budget.
    Status,
    /// Integrations with external services, and users' connections.
    Integrations {
        #[command(subcommand)]
        command: Box<super::integrations::AdminIntegrationsCommand>,
    },
    /// Mail: send a test mail.
    Mail {
        #[command(subcommand)]
        command: super::mail::AdminMailCommand,
    },
    /// The backends: where content runs, their state, spaces and
    /// instances. With a word, change one backend's state.
    Backends {
        #[command(subcommand)]
        command: Option<BackendsCommand>,
    },
    /// Rebuild spaces against the platform the server has now, such as
    /// after an upgrade of its host: each active version is deployed again
    /// with the space's settings, one space after another. A space that
    /// fails keeps what it ran; a space that follows a branch goes on
    /// following it.
    Rebuild {
        /// The spaces to rebuild.
        #[arg(
            value_name = "SPACE",
            required_unless_present_any = ["all", "image"],
            conflicts_with_all = ["all", "image"]
        )]
        spaces: Vec<SpaceName>,
        /// Every space with an active version.
        #[arg(long, conflicts_with = "image")]
        all: bool,
        /// The spaces whose active version runs on an older id of this
        /// configured image: after its reference moved to a new id, each
        /// is built again on the new one. `admin images` lists the ids.
        #[arg(long, value_name = "NAME", conflicts_with = "to_backend")]
        image: Option<String>,
        /// Rebuild spaces with an integration attached as `owner` too.
        /// Their owners must approve them again before the owner's
        /// account is used.
        #[arg(long)]
        include_owner_integrations: bool,
        /// Move the spaces to this backend. A space whose data directory
        /// is not empty stops while its data moves. Needs two backends of
        /// kinds that move spaces: `systemd` and `podman`.
        #[arg(long, value_name = "BACKEND")]
        to_backend: Option<String>,
        /// With --to-backend: move even to a backend that lacks a
        /// protection the space's backend has.
        #[arg(long, requires = "to_backend")]
        allow_weaker: bool,
        /// Start the rebuild and return; follow it with `admin rebuilds`.
        #[arg(long)]
        no_wait: bool,
    },
    /// The images of the backends that run content in images: the id each
    /// configured reference resolves to now, and each older id stored
    /// versions still need, with how many versions and spaces are on it.
    Images,
    /// The spaces that serve a program their publisher uploaded, of those
    /// you may open, whatever `rust.allow_binary` says now.
    Binaries,
    /// The nodes of the cluster: each start of a node's Hub that is not
    /// ended, and those that ended within a day. An installation with one
    /// node lists that node.
    Nodes {
        #[command(subcommand)]
        command: Option<NodesCommand>,
    },
    /// Show a rebuild, or cancel it after the deployment under way.
    Rebuilds {
        id: RebuildId,
        #[arg(long)]
        cancel: bool,
    },
}

#[derive(clap::Subcommand)]
enum NodesCommand {
    /// Confirm, once for the installation, that its spaces may run on
    /// several nodes at once. Without `--yes` it lists the spaces that
    /// have data and set no `capacity.nodes`, and changes nothing. A
    /// second node of the installation stays `joining` until this is done.
    Confirm {
        /// Record the confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Drain a node (stage 5, piece 5.2e1): from the node's next
    /// heartbeat it answers `404` on `/ready` and `200` on `/serving`,
    /// starts no instance, run or build, and stops its instances as they
    /// fall idle once other nodes have replaced them. `admin nodes`
    /// shows it as empty when nothing is left. A drain is not undone:
    /// stop the node, and start it again as a new member.
    Drain {
        /// The node's name, as `admin nodes` shows it.
        node: String,
        /// Stop what is left on the node after this long, for example
        /// `30s` or `10m`. Without it the node waits for ever.
        #[arg(long, value_name = "DURATION")]
        deadline: Option<openseat_types::units::Duration>,
        /// Do not ask first. A drain is not undone.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(clap::Subcommand)]
enum BackendsCommand {
    /// Let the backend take new spaces again, and start its spaces again
    /// after a stop.
    Open { name: String },
    /// Take no new space on the backend; its spaces go on. The default
    /// backend cannot be closed.
    Close { name: String },
    /// Stop the backend's instances and its runs under way; its spaces are
    /// unavailable until it is opened.
    Stop { name: String },
}

#[derive(clap::Subcommand)]
enum UsersCommand {
    /// List the accounts.
    List {
        /// Only users whose name contains this text.
        #[arg(short, long)]
        q: Option<String>,
    },
    /// Show one account.
    Show { name: String },
    /// Create an account. Its one-time password is printed once.
    Create {
        name: String,
        /// The name of a server role: viewer, publisher, admin or one an
        /// administrator made (`openseat admin roles list`).
        #[arg(long)]
        role: String,
        #[arg(long)]
        email: Option<String>,
    },
    /// Change an account.
    Update {
        name: String,
        /// The name of a server role.
        #[arg(long)]
        role: Option<String>,
        #[arg(long, conflicts_with = "no_email")]
        email: Option<String>,
        /// Remove the email address.
        #[arg(long)]
        no_email: bool,
        /// Disable the account; this ends its sessions.
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
        #[arg(long)]
        enable: bool,
        /// Replace the password with a new one-time password, printed once.
        #[arg(long)]
        reset_password: bool,
    },
    /// Delete an account.
    Delete {
        name: String,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
    /// Link an identity at a sign-in provider to an account, so that the
    /// person the provider reports under the subject signs in as it.
    Link {
        name: String,
        /// The provider's id in the server configuration.
        #[arg(long)]
        provider: String,
        /// The provider's unchanging identifier of the person. Not the
        /// email address.
        #[arg(long)]
        subject: String,
        /// Remove the account's local password as well.
        #[arg(long)]
        remove_password: bool,
    },
    /// Remove the link between an account and an identity at a provider.
    Unlink {
        name: String,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        subject: String,
    },
    /// List the identities linked to an account.
    Identities { name: String },
}

#[derive(clap::Subcommand)]
enum GroupsCommand {
    /// List the groups.
    List,
    /// Show one group.
    Show { name: String },
    /// Create a group.
    Create {
        name: String,
        /// A member, by user name; may be repeated.
        #[arg(long = "member", value_name = "USER")]
        members: Vec<String>,
    },
    /// Add users to a group.
    Add {
        name: String,
        #[arg(required = true, value_name = "USER")]
        users: Vec<String>,
    },
    /// Remove users from a group.
    Remove {
        name: String,
        #[arg(required = true, value_name = "USER")]
        users: Vec<String>,
    },
    /// Give a group a server role, or take its role away.
    Role {
        name: String,
        /// The name of a server role.
        #[arg(value_name = "ROLE", conflicts_with = "none")]
        role: Option<String>,
        /// Take the group's role away.
        #[arg(long)]
        none: bool,
    },
    /// Delete a group.
    Delete {
        name: String,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(clap::Subcommand)]
enum TokensCommand {
    /// List tokens: your own, or with --user another user's.
    List {
        #[arg(long, value_name = "NAME")]
        user: Option<String>,
    },
    /// Create a token. Its value is printed once.
    Create {
        /// What the token is for.
        #[arg(long)]
        label: String,
        /// What the token may do: read, deploy, run, admin, a permission, or
        /// a role as space-role:<role> or server-role:<role>; `:<space>` limits
        /// it where it may. May be repeated.
        #[arg(long = "scope", required = true, value_name = "ENTRY", value_parser = entry)]
        scopes: Vec<String>,
        /// When it expires: a time like 2027-01-31T00:00:00Z, or a duration
        /// from now like 90d; by default in 30 days.
        #[arg(long, value_name = "TIME")]
        expires: Option<Expiry>,
        /// Create it for another user.
        #[arg(long, value_name = "NAME")]
        user: Option<String>,
    },
    /// Show one token and what each entry of its scope gives now.
    Show { id: TokenId },
    /// Revoke a token by its id.
    Revoke { id: TokenId },
}

/// `openseat tokens`: the same without `--user`.
#[derive(clap::Args)]
pub struct OwnTokensArgs {
    #[command(subcommand)]
    command: OwnTokensCommand,
}

#[derive(clap::Subcommand)]
enum OwnTokensCommand {
    /// List your tokens.
    List,
    /// Create a token. Its value is printed once.
    Create {
        /// What the token is for.
        #[arg(long)]
        label: String,
        /// What the token may do: read, deploy, run, admin, a permission, or
        /// a role as space-role:<role> or server-role:<role>; `:<space>` limits
        /// it where it may. May be repeated.
        #[arg(
            long = "scope",
            required_unless_present = "connect",
            value_name = "ENTRY",
            value_parser = entry
        )]
        scopes: Vec<String>,
        /// When it expires: a time like 2027-01-31T00:00:00Z, or a duration
        /// from now like 90d; by default in 30 days, or 90 with --connect.
        #[arg(long, value_name = "TIME")]
        expires: Option<Expiry>,
        /// A token for Posit Connect's clients (RStudio, Positron,
        /// rsconnect-python), which only publishes through them. Needs a
        /// sign-in within the last 15 minutes.
        #[arg(long)]
        connect: bool,
        /// With --connect: only for this space (the scopes read and
        /// deploy:<space>).
        #[arg(
            long,
            value_name = "NAME",
            requires = "connect",
            conflicts_with = "scopes"
        )]
        space: Option<String>,
    },
    /// Show one token and what each entry of its scope gives now.
    Show { id: TokenId },
    /// Revoke a token by its id.
    Revoke { id: TokenId },
}

/// Reads a resource, changes it and writes it back with the revision read.
/// On a conflict, reads again and tries once more.
pub(super) fn update<T: DeserializeOwned, B: Serialize>(
    client: &Client,
    method: Method,
    path: &str,
    revision: impl Fn(&T) -> i64,
    body: impl Fn(&T) -> Result<B>,
) -> Result<T> {
    update_part(client, path, method, path, revision, body)
}

/// [`update`] of a part of the resource that is written at a path of its
/// own.
pub(super) fn update_part<T: DeserializeOwned, B: Serialize>(
    client: &Client,
    whole: &str,
    method: Method,
    path: &str,
    revision: impl Fn(&T) -> i64,
    body: impl Fn(&T) -> Result<B>,
) -> Result<T> {
    let mut retried = false;
    loop {
        let current: T = client.get(whole)?;
        match client.call(method, path, &body(&current)?, Some(revision(&current))) {
            Err(Failure::Api(e)) if e.code == ErrorCode::ConflictRevision && !retried => {
                eprintln!("It was changed meanwhile; trying once more on its new revision.");
                retried = true;
            }
            other => return other,
        }
    }
}

pub(super) fn confirm_delete(what: &str, yes: bool) -> Result<()> {
    if yes || output::confirm(&format!("Delete {what}? This cannot be undone.")) {
        Ok(())
    } else {
        Err(Failure::usage("not confirmed; nothing was deleted"))
    }
}

fn delete(ctx: &Ctx, client: &Client, path: &str, what: &str) -> Result<()> {
    client.send(Method::Delete, path, Payload::Empty, None, Auth::Token)?;
    ctx.out.emit(&serde_json::json!({ "deleted": what }), || {
        println!("Deleted {what}.");
    });
    Ok(())
}

/// Deletes an account. The Hub answers with the galaxies it left without an
/// owner, or with nothing.
fn delete_user(ctx: &Ctx, client: &Client, name: &str) -> Result<()> {
    let path = user_path(name);
    let reply = client.send(Method::Delete, &path, Payload::Empty, None, Auth::Token)?;
    // The account is gone by now, also where this program cannot read the
    // note of a newer Hub.
    let left = reply.parse::<OwnerlessGalaxies>().ok();
    let left = left.filter(|left| !left.is_empty());
    let mut shown = serde_json::json!({ "deleted": format!("user {name}") });
    if let Some(left) = &left {
        shown["ownerless"] = serde_json::json!(left);
    }
    ctx.out.emit(&shown, || {
        println!("Deleted user {name}.");
        if let Some(left) = &left {
            print_ownerless(left);
        }
    });
    Ok(())
}

/// The galaxies that lost their last owner with a change of an account.
fn print_ownerless(left: &OwnerlessGalaxies) {
    let mut names: Vec<_> = left.named.iter().map(|n| n.as_str().to_owned()).collect();
    if left.others > 0 {
        names.push(format!("{} you may not open", left.others));
    }
    println!("galaxies left without an owner: {}", names.join(", "));
}

fn print_user(user: &User) {
    println!("user:     {}", output::clean(&user.name));
    println!("role:     {}", output::clean(&user.role));
    println!("email:    {}", output::clean(&opt(user.email.as_ref())));
    println!("disabled: {}", user.disabled);
    println!("groups:   {}", output::clean(&user.groups.join(", ")));
    if let Some(left) = &user.ownerless {
        print_ownerless(left);
    }
    if user.must_change_password {
        println!("The user must replace a one-time password at the next sign-in.");
    }
    if let Some(password) = &user.one_time_password {
        // Shown here once by design: the administrator passes it on.
        println!("one-time password: {}", output::clean(password));
        println!("It is valid for 24 hours and is not shown again.");
    }
}

fn users(ctx: &Ctx, command: UsersCommand) -> Result<()> {
    let client = ctx.client()?;
    let mut was_reset = false;
    let user: User = match command {
        UsersCommand::List { q } => {
            let page: Page<User> = client.list_all(|after| {
                format!(
                    "{}{}",
                    users::LIST.path,
                    UserListQuery {
                        limit: Some(200),
                        after,
                        q: q.clone()
                    }
                    .to_query()
                )
            })?;
            ctx.out.emit(&page, || {
                let rows: Vec<_> = page
                    .items
                    .iter()
                    .map(|u| {
                        vec![
                            u.name.clone(),
                            u.role.clone(),
                            opt(u.email.as_ref()),
                            if u.disabled { "disabled" } else { "" }.to_owned(),
                            u.groups.join(","),
                        ]
                    })
                    .collect();
                table(&["NAME", "ROLE", "EMAIL", "", "GROUPS"], &rows);
            });
            return Ok(());
        }
        UsersCommand::Show { name } => client.get(&user_path(&name))?,
        UsersCommand::Create { name, role, email } => client.call(
            Method::Post,
            users::CREATE.path,
            &CreateUser { name, email, role },
            None,
        )?,
        UsersCommand::Update {
            name,
            role,
            email,
            no_email,
            disable,
            enable,
            reset_password,
        } => {
            let body = UpdateUser {
                email: if no_email {
                    Some(None)
                } else {
                    email.map(Some)
                },
                role,
                disabled: if disable {
                    Some(true)
                } else if enable {
                    Some(false)
                } else {
                    None
                },
                reset_password,
            };
            if body == UpdateUser::default() {
                return Err(Failure::usage(
                    "nothing to change; give --role, --email, --no-email, --disable, --enable or --reset-password",
                ));
            }
            was_reset = reset_password;
            update(
                &client,
                Method::Patch,
                &user_path(&name),
                |u: &User| u.revision,
                |_| Ok(body.clone()),
            )?
        }
        UsersCommand::Delete { name, yes } => {
            confirm_delete(&format!("the user `{name}`"), yes)?;
            return delete_user(ctx, &client, &name);
        }
        UsersCommand::Link {
            name,
            provider,
            subject,
            remove_password,
        } => {
            let linked: Identity = client.call(
                Method::Post,
                &identities_path(&name),
                &LinkIdentity {
                    provider,
                    subject,
                    remove_password,
                },
                None,
            )?;
            ctx.out.emit(&linked, || {
                println!(
                    "Linked: whoever the provider `{}` reports as `{}` signs in as {}.",
                    output::clean(&linked.provider),
                    output::clean(&linked.subject),
                    output::clean(&name)
                );
                if remove_password {
                    println!("The account's local password is removed.");
                }
            });
            return Ok(());
        }
        UsersCommand::Unlink {
            name,
            provider,
            subject,
        } => {
            let linked: Vec<Identity> = client.get(&identities_path(&name))?;
            let Some(found) = linked
                .iter()
                .find(|i| i.provider == provider && i.subject == subject)
            else {
                return Err(Failure::usage(format!(
                    "the user `{name}` has no identity `{subject}` at the provider `{provider}`; \
                     `openseat admin users identities {name}` lists what is linked"
                )));
            };
            return delete(
                ctx,
                &client,
                &identity_path(&name, &found.id),
                &format!("the link of {name} to {subject} at {provider}"),
            );
        }
        UsersCommand::Identities { name } => {
            let linked: Vec<Identity> = client.get(&identities_path(&name))?;
            ctx.out.emit(&linked, || {
                if linked.is_empty() {
                    println!("No identity at a provider is linked to this account.");
                }
                for identity in &linked {
                    println!(
                        "{}  {}",
                        output::clean(&identity.provider),
                        output::clean(&identity.subject)
                    );
                }
            });
            return Ok(());
        }
    };
    ctx.out.emit(&user, || {
        print_user(&user);
        if was_reset {
            println!(
                "The user's sessions have ended and the user's tokens are revoked. After choosing \
                 a new password the user runs `openseat login` again where a token was used."
            );
        }
    });
    Ok(())
}

fn groups(ctx: &Ctx, command: GroupsCommand) -> Result<()> {
    let client = ctx.client()?;
    let change_members = |name: &str, change: &dyn Fn(&mut Vec<String>)| {
        update(
            &client,
            Method::Put,
            &group_path(name),
            |g: &Group| g.revision,
            |g| {
                let mut members = g.members.clone();
                change(&mut members);
                members.sort();
                members.dedup();
                Ok(GroupBody {
                    name: g.name.clone(),
                    members,
                    role: None,
                })
            },
        )
    };
    let group: Group = match command {
        GroupsCommand::List => {
            let page: Page<Group> = client.list_all(|after| {
                format!(
                    "{}{}",
                    groups::LIST.path,
                    PageQuery {
                        limit: Some(200),
                        after
                    }
                    .to_query()
                )
            })?;
            ctx.out.emit(&page, || {
                let rows: Vec<_> = page
                    .items
                    .iter()
                    .map(|g| {
                        vec![
                            g.name.clone(),
                            g.role.clone().unwrap_or_else(|| "-".to_owned()),
                            g.members.join(","),
                        ]
                    })
                    .collect();
                table(&["NAME", "ROLE", "MEMBERS"], &rows);
            });
            return Ok(());
        }
        GroupsCommand::Show { name } => client.get(&group_path(&name))?,
        GroupsCommand::Create { name, members } => client.call(
            Method::Post,
            groups::CREATE.path,
            &GroupBody {
                name,
                members,
                role: None,
            },
            None,
        )?,
        GroupsCommand::Add { name, users } => {
            change_members(&name, &|members| members.extend(users.iter().cloned()))?
        }
        GroupsCommand::Remove { name, users } => {
            change_members(&name, &|members| members.retain(|m| !users.contains(m)))?
        }
        GroupsCommand::Role { name, role, none } => {
            let new = match (role, none) {
                (Some(role), false) => Some(role),
                (None, true) => None,
                _ => {
                    return Err(Failure::usage(
                        "Give the name of a server role, or `--none` to take the role away.",
                    ));
                }
            };
            update(
                &client,
                Method::Put,
                &group_path(&name),
                |g: &Group| g.revision,
                |g| {
                    Ok(GroupBody {
                        name: g.name.clone(),
                        members: g.members.clone(),
                        role: Some(new.clone()),
                    })
                },
            )?
        }
        GroupsCommand::Delete { name, yes } => {
            confirm_delete(&format!("the group `{name}`"), yes)?;
            return delete(ctx, &client, &group_path(&name), &format!("group {name}"));
        }
    };
    ctx.out.emit(&group, || {
        println!("group:   {}", output::clean(&group.name));
        println!(
            "role:    {}",
            output::clean(group.role.as_deref().unwrap_or("none"))
        );
        println!("members: {}", output::clean(&group.members.join(", ")));
    });
    Ok(())
}

/// `--expires`: a time, or a duration from now.
#[derive(Clone, Copy, Debug)]
pub enum Expiry {
    At(Timestamp),
    In(openseat_types::units::Duration),
}

impl std::str::FromStr for Expiry {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        if let Ok(at) = s.parse::<Timestamp>() {
            return Ok(Expiry::At(at));
        }
        s.parse().map(Expiry::In).map_err(|_| {
            format!("`{s}` is neither a time like 2027-01-31T00:00:00Z nor a duration like 90d")
        })
    }
}

impl Expiry {
    fn at(self) -> Timestamp {
        match self {
            Expiry::At(at) => at,
            Expiry::In(d) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis());
                let at = now.saturating_add(u128::from(d.as_millis()));
                Timestamp::from_millis(i64::try_from(at).unwrap_or(i64::MAX))
            }
        }
    }
}

fn list_tokens(ctx: &Ctx, client: &Client, user: Option<String>) -> Result<()> {
    let page: Page<Token> = client.list_all(|after| {
        format!(
            "{}{}",
            tokens::LIST.path,
            TokenListQuery {
                limit: Some(200),
                after,
                user: user.clone()
            }
            .to_query()
        )
    })?;
    ctx.out.emit(&page, || {
        let rows: Vec<_> = page
            .items
            .iter()
            .map(|t| {
                vec![
                    t.id.to_string(),
                    t.user.clone(),
                    t.label.clone(),
                    t.form.to_string(),
                    t.entry_texts().join(","),
                    t.expires_at.to_string(),
                    opt(t.last_used_at.as_ref()),
                ]
            })
            .collect();
        table(
            &[
                "ID",
                "USER",
                "LABEL",
                "FORM",
                "SCOPES",
                "EXPIRES",
                "LAST USED",
            ],
            &rows,
        );
    });
    Ok(())
}

/// `--scope`: the grammar is checked here, and the text is sent as written.
/// The Hub reads a role by its name.
fn entry(text: &str) -> std::result::Result<String, String> {
    ScopeEntry::parse_asked(text)
        .map(|_| text.to_owned())
        .map_err(|e| e.to_string())
}

fn show_token(ctx: &Ctx, client: &Client, id: TokenId) -> Result<()> {
    let shown: TokenShown = client.get(&token_path(id))?;
    ctx.out.emit(&shown, || print_token(&shown));
    Ok(())
}

fn print_token(shown: &TokenShown) {
    let joined = |items: &[String]| output::clean(&items.join(", "));
    let token = &shown.token;
    println!("id:       {}", token.id);
    println!("user:     {}", output::clean(&token.user));
    println!("label:    {}", output::clean(&token.label));
    println!("form:     {}", token.form);
    println!("expires:  {}", token.expires_at);
    println!("scope:");
    for entry in &shown.gives {
        println!("  {}", output::clean(&entry.entry));
        let missing: Vec<String> = entry
            .permissions
            .iter()
            .filter(|p| !entry.held.contains(p))
            .cloned()
            .collect();
        if entry.role_deleted {
            println!("    gives:  nothing: the role was deleted");
        } else if entry.held.is_empty() && !missing.is_empty() && missing != ["*"] {
            println!(
                "    gives:  nothing now: the account does not hold {}",
                joined(&missing)
            );
        } else if entry.held == ["*"] {
            println!("    gives:  everything the account holds");
        } else if entry.held.is_empty() {
            println!("    gives:  nothing");
        } else {
            println!("    gives:  {}", joined(&entry.held));
            if !missing.is_empty() {
                println!("    not held: {}", joined(&missing));
            }
        }
        if entry.spaces.is_empty() && entry.spaces_more > 0 {
            println!(
                "    spaces: {} that this credential may not open",
                entry.spaces_more
            );
        } else if !entry.spaces.is_empty() {
            let names: Vec<String> = entry.spaces.iter().map(ToString::to_string).collect();
            let more = match entry.spaces_more {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            println!("    spaces: {}{more}", joined(&names));
        }
    }
}

/// What to do with a new token of Posit Connect's form.
const REGISTER_CONNECT_TOKEN: &str = "Register it as the API key of this server in RStudio \
     (rsconnect::connectApiUser), Posit Publisher or rsconnect-python \
     (rsconnect add --api-key).";

fn create_token(ctx: &Ctx, client: &Client, body: &CreateToken) -> Result<()> {
    let token: Token = client.call(Method::Post, tokens::CREATE.path, body, None)?;
    // The value is the result of this command: it is shown once, here.
    ctx.out.emit(&token, || {
        println!("id:      {}", token.id);
        println!("user:    {}", output::clean(&token.user));
        println!("expires: {}", token.expires_at);
        match &token.value {
            Some(value) => {
                println!("token:   {}", output::clean(value));
                println!("Keep it now; it is not shown again.");
                if token.form == TokenForm::Connect {
                    println!("{REGISTER_CONNECT_TOKEN}");
                }
            }
            None => println!("The server did not return the token's value."),
        }
    });
    Ok(())
}

fn revoke_token(ctx: &Ctx, client: &Client, id: TokenId) -> Result<()> {
    client.send(
        Method::Delete,
        &token_path(id),
        Payload::Empty,
        None,
        Auth::Token,
    )?;
    ctx.out.emit(&serde_json::json!({ "revoked": id }), || {
        println!("Revoked token {id}.");
    });
    Ok(())
}

pub fn own_tokens(ctx: &Ctx, args: OwnTokensArgs) -> Result<()> {
    let client = ctx.client()?;
    match args.command {
        OwnTokensCommand::List => list_tokens(ctx, &client, None),
        OwnTokensCommand::Show { id } => show_token(ctx, &client, id),
        OwnTokensCommand::Create {
            label,
            scopes,
            expires,
            connect,
            space,
        } => {
            let scopes = match space {
                Some(space) => vec![
                    TokenScope::Read.to_string(),
                    format!("deploy:{space}")
                        .parse::<TokenScope>()
                        .map_err(|e| Failure::Usage(format!("--space: {e}")))?
                        .to_string(),
                ],
                None => scopes,
            };
            create_token(
                ctx,
                &client,
                &CreateToken {
                    label,
                    scopes,
                    expires_at: expires.map(Expiry::at),
                    user: None,
                    form: if connect {
                        TokenForm::Connect
                    } else {
                        TokenForm::Hub
                    },
                },
            )
        }
        OwnTokensCommand::Revoke { id } => revoke_token(ctx, &client, id),
    }
}

fn status(ctx: &Ctx) -> Result<()> {
    let status: AdminStatus = ctx.client()?.get(admin::STATUS.path)?;
    ctx.out.emit(&status, || {
        let s = &status;
        println!(
            "node:     {} on {} ({})",
            output::clean(&s.node.id),
            output::clean(&s.node.host),
            output::clean(&s.node.platform)
        );
        println!(
            "backend:  {} ({}), {}",
            output::clean(&s.backend.name),
            word(&s.backend.kind),
            if s.backend.ready {
                "ready"
            } else {
                "NOT ready: a required protection is missing"
            }
        );
        for p in &s.backend.protections {
            let state = if p.present {
                "present".to_owned()
            } else if let Some(held) = &p.held_missing {
                // What the safeguards hold, whatever the backend declares.
                format!("held {}", output::clean(held))
            } else if p.pending {
                // What a deployment that requires it reads (C109).
                let last = p
                    .decided_at
                    .map(|at| format!(", last decided at {at}"))
                    .unwrap_or_default();
                format!("PENDING: not established yet{last}")
            } else {
                "missing".to_owned()
            };
            println!(
                "  {:<22} {state}{}",
                word(&p.name),
                if p.required { ", required" } else { "" }
            );
        }
        // A part that was not read is said unknown, never as if it were
        // found absent; the warnings below say why.
        let unread = |part: &str| s.unknown.iter().any(|u| u == part);
        println!(
            "database: {}, {}, schema {}",
            output::clean(&s.database.kind),
            if unread("database") {
                "UNKNOWN (not read)"
            } else if s.database.available {
                "available"
            } else {
                "NOT available"
            },
            s.database.schema_version
        );
        println!(
            "versions: hub {}, api {}, project schema {:?}, plan {}, uv {}, renv {}",
            output::clean(&s.versions.hub),
            output::clean(&s.versions.api.join(",")),
            s.versions.project_schema,
            s.versions.plan,
            if unread("versions.uv") {
                "UNKNOWN".to_owned()
            } else {
                output::clean(&opt(s.versions.uv.as_ref()))
            },
            output::clean(&opt(s.versions.renv.as_ref())),
        );
        println!(
            "budget:   {} of {} instances, {} of {} memory",
            s.host_budget.instances,
            s.host_budget.max_instances,
            s.host_budget.memory,
            s.host_budget
                .max_memory
                .map_or_else(|| "unchecked".to_owned(), |m| m.to_string()),
        );
        println!("content:  {}", word(&s.content_mode));
        if unread("backends") {
            println!("backends: UNKNOWN (not read)");
        }
        print_status_backends(&s.backends);
        // Held because they could not be put right (C129(1), (3)).
        for held in &s.environments_held {
            println!(
                "held:     environment {} on {}, since {} ({} tries): {}: {}",
                output::clean(&held.key),
                output::clean(held.backend.as_deref().unwrap_or("an unknown backend")),
                held.since,
                held.tries,
                held.code.as_str(),
                output::clean(&held.message),
            );
        }
        // They go on, so it is a note (RS-29).
        if unread("uploaded_programs_switched_off") {
            println!(
                "programs: UNKNOWN (which spaces serve an uploaded program while \
                 `rust.allow_binary` is off was not read)"
            );
        }
        if !s.uploaded_programs_switched_off.is_empty() {
            let names: Vec<_> = s
                .uploaded_programs_switched_off
                .iter()
                .map(SpaceName::as_str)
                .collect();
            println!(
                "programs: note: `rust.allow_binary` is off, and these spaces, of those you may \
                 open, serve an uploaded program: {}. They go on, and may be restarted and configured. They cannot be \
                 deployed with such a program, rolled back to one, rebuilt or moved until it is on",
                names.join(", ")
            );
        }
        if unread("ownerless") {
            println!("galaxies: UNKNOWN (which galaxies have no owner was not read)");
        }
        if !s.ownerless.is_empty() {
            let names: Vec<_> = s.ownerless.iter().map(|name| name.as_str()).collect();
            println!(
                "galaxies: note: no enabled account is an owner of these galaxies, of those you \
                 may open: {}",
                names.join(", ")
            );
        }
        for warning in &s.warnings {
            println!("warning:  {}", output::clean(warning));
        }
    });
    Ok(())
}

/// `admin binaries` (RS6): the spaces that serve an uploaded program.
fn binaries(ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    let page: Page<UploadedProgram> = client
        .list_all(|after| {
            let query = PageQuery {
                limit: Some(200),
                after,
            };
            format!("{}{}", admin::BINARIES.path, query.to_query())
        })
        .map_err(|e| super::integrations::older_hub_for(&client, e, "uploaded programs"))?;
    ctx.out.emit(&page, || {
        if page.items.is_empty() {
            println!("No space serves an uploaded program, of those you may open.");
            return;
        }
        let rows: Vec<_> = page
            .items
            .iter()
            .map(|serves| {
                let (arch, linking, glibc) = match &serves.program {
                    Program::Uploaded {
                        arch,
                        linking,
                        glibc,
                        ..
                    } => (Some(arch), Some(linking), glibc.as_ref()),
                    Program::Built { .. } | Program::Elixir { .. } | Program::Unknown => {
                        (None, None, None)
                    }
                };
                vec![
                    serves.space.to_string(),
                    serves.version.to_string(),
                    super::space::program_text(&serves.program),
                    opt(arch),
                    opt(linking),
                    opt(glibc),
                    opt(serves.deployed_by.as_ref()),
                    serves.deployed_at.to_string(),
                ]
            })
            .collect();
        table(
            &[
                "SPACE",
                "VERSION",
                "PROGRAM",
                "ARCH",
                "LINKING",
                "GLIBC",
                "DEPLOYED BY",
                "DEPLOYED",
            ],
            &rows,
        );
    });
    Ok(())
}

/// Each backend of `admin status` (stage 4): its state, whether it is for
/// testing only or unprotected, its standing warning, and when its
/// protections were last established.
fn print_status_backends(backends: &[BackendInfo]) {
    for b in backends {
        let mut marks = Vec::new();
        if b.default {
            marks.push("default".to_owned());
        }
        marks.push(word(&b.state));
        if b.testing_only {
            marks.push("TESTING ONLY".to_owned());
        }
        if b.unprotected {
            marks.push("UNPROTECTED".to_owned());
        }
        println!(
            "backends: {} ({}), {}; {} spaces, {} instances; protections established {}",
            output::clean(&b.name),
            output::clean(&b.kind),
            marks.join(", "),
            b.spaces,
            b.instances,
            b.established_at
                .map_or_else(|| "not yet".to_owned(), |at| at.to_string()),
        );
        if let Some(warning) = &b.warning {
            println!("  {}", output::clean(warning));
        }
        if let Some(sweep) = &b.sweep {
            for line in sweep_lines(sweep) {
                println!("  {line}");
            }
        }
        if let Some(token) = &b.api_token {
            println!("  {}", token_line(token));
        }
        if let Some(volumes) = &b.volumes {
            println!("  {}", output::clean(&volumes_line(volumes)));
        }
        if b.unknown.iter().any(|part| part == "volumes") {
            println!("  volumes: UNKNOWN (what it can do for them was not read)");
        }
    }
}

/// Whether a backend can keep volumes, and how their quotas are kept.
fn volumes_line(volumes: &backends::VolumesInfo) -> String {
    use openseat_types::api::galaxies::QuotaMethod;
    let kept = match volumes.quota {
        Some(QuotaMethod::Hard) => "volumes: quotas are enforced by the file system",
        Some(QuotaMethod::Measured) => "volumes: quotas are NOT enforced, only measured",
        Some(QuotaMethod::Unknown) => {
            "volumes: how quotas are kept is not known to this release of the command"
        }
        None => "volumes: none can be made now",
    };
    match &volumes.reason {
        Some(reason) => format!("{kept}: {reason}"),
        None => kept.to_owned(),
    }
}

/// The token of a Hub outside the cluster (stage 6, C83): its end, with
/// the level `check` gives it. For a kubeconfig (C98) its text names the
/// context, the server and the credential's kind.
fn token_line(token: &backends::ApiTokenInfo) -> String {
    use backends::TokenLevel;
    let level = match token.level {
        TokenLevel::Good => "",
        TokenLevel::Warning | TokenLevel::Unknown => "warning: ",
        TokenLevel::Problem => "PROBLEM: ",
    };
    let what = if token.context.is_some() || token.credential.is_some() {
        "API credential (kubeconfig)"
    } else {
        "API token"
    };
    format!("{what}: {level}{}", output::clean(&token.text))
}

/// The sweep of pods without a row on a backend of pods (stage 6, C35):
/// whether it is on, and when it is shut why, which pods were found
/// without a row and what to run.
fn sweep_lines(sweep: &backends::SweepInfo) -> Vec<String> {
    use backends::SweepState;
    let what = "sweep of pods without a row in the database";
    let mut lines = Vec::new();
    match sweep.state {
        SweepState::Open => lines.push(format!("{what}: open (such a pod is deleted)")),
        SweepState::Waiting => lines.push(format!(
            "{what}: not judged yet (no complete list of the pods was read since the start; \
             none is deleted)"
        )),
        SweepState::Unknown => lines.push(format!("{what}: in a state this program does not know")),
        SweepState::Shut => {
            lines.push(format!(
                "{what}: SHUT (none is deleted): {}",
                output::clean(sweep.why.as_deref().unwrap_or("no reason was given"))
            ));
            lines.push(if sweep.unknown_pods.is_empty() {
                "pods found without a row: none at the first complete list".to_owned()
            } else {
                format!(
                    "pods found without a row: {}: {}",
                    sweep.unknown_pods.len(),
                    sweep
                        .unknown_pods
                        .iter()
                        .map(|pod| output::clean(pod))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
            if let Some(to_open) = &sweep.to_open {
                lines.push(format!("to turn it on: {}", output::clean(to_open)));
            }
        }
    }
    lines
}

/// The line of one space of a rebuild.
fn rebuild_rows(rebuild: &Rebuild) -> Vec<Vec<String>> {
    rebuild
        .spaces
        .iter()
        .map(|s| {
            vec![
                s.space.to_string(),
                s.state.to_string(),
                opt(s.deployment_id.as_ref()),
                opt(s.reason.as_ref()),
            ]
        })
        .collect()
}

fn print_rebuild(rebuild: &Rebuild) {
    println!(
        "rebuild {}: {}, by {}",
        rebuild.id,
        rebuild.state,
        output::clean(&opt(rebuild.requested_by.as_ref()))
    );
    table(
        &["SPACE", "STATE", "DEPLOYMENT", "REASON"],
        &rebuild_rows(rebuild),
    );
}

/// How a rebuild ended, in a line; a failure, for the exit code, when a
/// space failed or the rebuild was cancelled.
fn rebuild_outcome(rebuild: &Rebuild) -> Result<String> {
    let count =
        |state: RebuildSpaceState| rebuild.spaces.iter().filter(|s| s.state == state).count();
    let line = format!(
        "Rebuild {} {}: {} succeeded, {} failed, {} skipped.",
        rebuild.id,
        rebuild.state,
        count(RebuildSpaceState::Succeeded),
        count(RebuildSpaceState::Failed),
        count(RebuildSpaceState::Skipped),
    );
    if count(RebuildSpaceState::Failed) > 0 || rebuild.state == RebuildState::Cancelled {
        return Err(Failure::RunEnded {
            code: 1,
            message: format!(
                "{line} A space that failed keeps what it ran; `openseat deploy --follow \
                 <deployment>` shows why."
            ),
        });
    }
    Ok(line)
}

/// The rows of `admin images`: one per id, the current one first, then
/// the older ones a version or an environment still refers to. A name no
/// longer configured has only older ids, marked so.
fn image_rows(images: &[ImageInfo]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let row = |name: &str, which: &str, id: &ImageIdInfo| {
        let mut state = if id.examined {
            id.state.to_string()
        } else {
            "not examined".to_owned()
        };
        if let Some(reason) = id.reason.as_ref().filter(|_| id.examined) {
            state = format!("{state}: {reason}");
        }
        vec![
            name.to_owned(),
            which.to_owned(),
            id.id.chars().take(12).collect(),
            state,
            format!("{} {} {}", id.os, id.os_version, id.arch),
            id.spaces.to_string(),
            id.versions.to_string(),
            id.environments.to_string(),
        ]
    };
    for image in images {
        if !image.configured {
            for id in &image.older {
                rows.push(row(&image.name, "older, not configured", id));
            }
            continue;
        }
        match &image.current {
            Some(id) => rows.push(row(&image.name, "current", id)),
            None => rows.push(vec![
                image.name.clone(),
                "current".to_owned(),
                "-".to_owned(),
                format!("absent: the runtime has no image `{}`", image.reference),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
            ]),
        }
        for id in &image.older {
            rows.push(row(&image.name, "older", id));
        }
    }
    rows
}

/// `admin images` (piece 4.3-I).
fn images(ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    let images = client.images()?;
    ctx.out.emit(&images, || {
        if images.is_empty() {
            println!("No backend of this server runs content in images.");
            return;
        }
        table(
            &[
                "IMAGE",
                "WHICH",
                "ID",
                "STATE",
                "PLATFORM",
                "SPACES",
                "VERSIONS",
                "ENVIRONMENTS",
            ],
            &image_rows(&images),
        );
        println!(
            "SPACES: spaces whose active version is on the id. VERSIONS: retained versions \
             on it, apart from the active ones. An id stays on the host, with its keep tag, while a \
             version or an environment refers to it."
        );
        if images.iter().any(|i| i.configured && !i.older.is_empty()) {
            println!(
                "`openseat admin rebuild --image <IMAGE>` builds the spaces on an older id on \
                 the current one."
            );
        }
    });
    Ok(())
}

/// `admin nodes confirm [--yes]` (stage 5, C98).
fn confirm_nodes(ctx: &Ctx, yes: bool) -> Result<()> {
    let client = ctx.client()?;
    let before = client.confirmation()?;
    if let Some(at) = before.confirmed_at {
        ctx.out.emit(&before, || {
            println!("Already confirmed ({at}); nothing is asked again.");
        });
        return Ok(());
    }
    if !yes {
        ctx.out.emit(&before, || {
            if before.spaces.is_empty() {
                println!("No space has data and leaves `capacity.nodes` unset.");
            } else {
                println!(
                    "These spaces have data and set no `capacity.nodes`. With a second node they \
                     run on several nodes at once; an application that keeps a database file in \
                     its data is destroyed by that. Set `capacity.nodes = \"one\"` for such a \
                     space first."
                );
                let rows: Vec<Vec<String>> = before
                    .spaces
                    .iter()
                    .map(|space| {
                        vec![
                            output::clean(&space.name),
                            space
                                .backend
                                .as_deref()
                                .map_or_else(|| "-".to_owned(), output::clean),
                        ]
                    })
                    .collect();
                table(&["SPACE", "BACKEND"], &rows);
            }
            println!("Nothing was changed. `openseat admin nodes confirm --yes` records the confirmation.");
        });
        return Ok(());
    }
    let after = client.confirm_nodes()?;
    ctx.out.emit(&after, || {
        println!("Confirmed: the installation's spaces may run on several nodes.");
    });
    Ok(())
}

/// `admin nodes drain <node> [--deadline <duration>]` (stage 5, piece
/// 5.2e1).
fn drain_node(
    ctx: &Ctx,
    node: &str,
    deadline: Option<openseat_types::units::Duration>,
    yes: bool,
) -> Result<()> {
    if !yes
        && !output::confirm(&format!(
            "Drain the node {}? A drain is not undone: the node takes no new work, and starts \
             again only as a new member after it is stopped.",
            output::clean(node)
        ))
    {
        return Err(Failure::usage("not confirmed; nothing was drained"));
    }
    let client = ctx.client()?;
    let answer = client.drain_node(node, deadline)?;
    ctx.out.emit(&answer, || {
        println!(
            "The node {} is {}. It answers `404` on `/ready` and `200` on `/serving` from its \
             next heartbeat, and takes no new work.",
            output::clean(&answer.name),
            answer.state.as_str()
        );
        match deadline {
            Some(after) => println!(
                "What is left on it is stopped after {after}. `openseat admin nodes` shows the \
                 node as empty when nothing is left."
            ),
            None => println!(
                "`openseat admin nodes` shows the node as empty when nothing is left; stop the \
                 node then. A drain is not undone: the node starts again as a new member."
            ),
        }
        println!(
            "What the node cannot see, it neither counts nor stops: while a backend does not \
             answer, it is not shown as empty, and `openseat admin nodes` says why."
        );
        for warning in &answer.warnings {
            println!("warning: {}", output::clean(warning));
        }
    });
    Ok(())
}

/// `admin nodes` (stage 5, piece 5.2a2).
fn nodes(ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    let answer = client.nodes()?;
    ctx.out.emit(&answer, || {
        let rows: Vec<Vec<String>> = answer
            .nodes
            .iter()
            .map(|node| {
                let state = match (node.ended, node.empty) {
                    (Some(why), _) => format!("{} ({})", node.state.as_str(), why.as_str()),
                    (None, Some(true)) => format!("{} (empty)", node.state.as_str()),
                    (None, _) => node.state.as_str().to_owned(),
                };
                let name = if node.this {
                    format!("{} *", output::clean(&node.name))
                } else {
                    output::clean(&node.name)
                };
                vec![
                    name,
                    state,
                    output::clean(&node.id),
                    node.pid.to_string(),
                    node.heartbeat_age_ms
                        .map_or_else(|| "-".to_owned(), |ms| format!("{}s", ms / 1000)),
                    node.storage
                        .map_or_else(|| "-".to_owned(), |storage| storage.as_str().to_owned()),
                    node.instances
                        .map_or_else(|| "-".to_owned(), |count| count.to_string()),
                    output::clean(&node.release),
                    output::clean(&node.platform),
                    node.started_at.to_string(),
                ]
            })
            .collect();
        table(
            &[
                "NODE",
                "STATE",
                "ID",
                "PID",
                "HEARTBEAT",
                "STORAGE",
                "INSTANCES",
                "RELEASE",
                "PLATFORM",
                "STARTED",
            ],
            &rows,
        );
        println!(
            "`*` marks the node that answered. HEARTBEAT is the age of the node's last \
             heartbeat by the database's clock. STORAGE is whether the node's data directory \
             answers: a node shown as `stuck` takes no new work. INSTANCES is the number of \
             instances the node published with its last heartbeat; it is a few seconds old."
        );
        let mut said_reference = false;
        for node in &answer.nodes {
            for warning in &node.warnings {
                println!(
                    "warning: node {}: {}",
                    output::clean(&node.name),
                    output::clean(warning)
                );
            }
            // What cannot be compared is said (C136(2)).
            match node.likeness {
                Some(NodeLikeness::Reference) if !said_reference => {
                    said_reference = true;
                    println!(
                        "note: every node must match the node {}",
                        output::clean(&node.name)
                    );
                }
                Some(NodeLikeness::NotRecorded) => println!(
                    "note: node {} is not compared: it records no fingerprints (a release before \
                     this piece)",
                    output::clean(&node.name)
                ),
                Some(NodeLikeness::NoReference) => println!(
                    "note: node {} is not compared: no node records fingerprints yet",
                    output::clean(&node.name)
                ),
                _ => {}
            }
            for difference in &node.differences {
                println!(
                    "{}: node {} differs from the cluster in `{}`{}",
                    if difference.enforced {
                        "warning"
                    } else {
                        "note"
                    },
                    output::clean(&node.name),
                    output::clean(&difference.item),
                    match (difference.enforced, node.state) {
                        // Only a node that is joining stays joining.
                        (true, NodeState::Joining) => {
                            ": it must be equal, and the node stays joining until it is"
                        }
                        (true, _) => ": it must be equal",
                        (false, _) => "",
                    }
                );
            }
        }
    });
    Ok(())
}

/// `admin rebuild`: starts a rebuild and follows it to its end, printing
/// each space as it ends.
fn rebuild(ctx: &Ctx, request: RebuildRequest, no_wait: bool) -> Result<()> {
    let client = ctx.client()?;
    if let Some(to) = &request.to_backend {
        ctx.out.progress(&format!(
            "notice: each space moves to the backend `{}`. A space whose data directory is not \
             empty stops first: its instances drain, its queued and running runs are \
             cancelled, and requests wait until it starts on `{}`.",
            output::clean(to),
            output::clean(to)
        ));
    }
    let started: Rebuild = client.call(Method::Post, rebuilds::CREATE.path, &request, None)?;
    if no_wait {
        ctx.out.emit(&started, || {
            print_rebuild(&started);
            println!(
                "Rebuild {} goes on on the server. Follow it with `openseat admin rebuilds {}`.",
                started.id, started.id
            );
        });
        return Ok(());
    }
    for skipped in started
        .spaces
        .iter()
        .filter(|s| s.state == RebuildSpaceState::Skipped)
    {
        ctx.out.progress(&format!(
            "skipped {}: {}",
            skipped.space,
            output::clean(&opt(skipped.reason.as_ref()))
        ));
    }
    let mut shown: Vec<(SpaceName, RebuildSpaceState)> = started
        .spaces
        .iter()
        .map(|s| (s.space.clone(), s.state))
        .collect();
    // The phase of each space's move, as last shown.
    let mut phases: Vec<(SpaceName, String)> = Vec::new();
    let mut failed_reads = 0;
    let rebuild = loop {
        let now: Rebuild = match client.get(&rebuild_path(&started.id)) {
            Ok(now) => {
                failed_reads = 0;
                now
            }
            // The server may restart during a rebuild, which goes on.
            Err(Failure::Unreachable(why)) if failed_reads < 30 => {
                failed_reads += 1;
                ctx.out
                    .progress(&format!("the server did not answer ({why}); asking again"));
                std::thread::sleep(std::time::Duration::from_secs(2));
                continue;
            }
            Err(other) => return Err(other),
        };
        for space in &now.spaces {
            if let Some(phase) = &space.phase {
                let seen = phases.iter_mut().find(|(name, _)| *name == space.space);
                if seen.as_ref().is_none_or(|(_, last)| last != phase) {
                    ctx.out.progress(&format!(
                        "{}: moving: {}",
                        space.space,
                        output::clean(phase)
                    ));
                    match seen {
                        Some(entry) => entry.1.clone_from(phase),
                        None => phases.push((space.space.clone(), phase.clone())),
                    }
                }
            }
            let before = shown.iter_mut().find(|(name, _)| *name == space.space);
            let changed = before
                .as_ref()
                .is_none_or(|(_, state)| *state != space.state);
            if changed {
                let line = match space.state {
                    RebuildSpaceState::Deploying => format!("{}: deploying", space.space),
                    RebuildSpaceState::Succeeded => format!("{}: succeeded", space.space),
                    RebuildSpaceState::Failed | RebuildSpaceState::Skipped => format!(
                        "{}: {}: {}",
                        space.space,
                        space.state,
                        output::clean(&opt(space.reason.as_ref()))
                    ),
                    RebuildSpaceState::Waiting => continue,
                    RebuildSpaceState::Unknown => format!(
                        "{}: in a state this client does not know; a newer client shows it",
                        space.space
                    ),
                };
                ctx.out.progress(&line);
                match before {
                    Some(entry) => entry.1 = space.state,
                    None => shown.push((space.space.clone(), space.state)),
                }
            }
        }
        if now.state != RebuildState::Running {
            break now;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    };
    // With `--json` the rebuild is the result; without, its spaces were
    // printed as they ended.
    ctx.out.emit(&rebuild, || {});
    let line = rebuild_outcome(&rebuild)?;
    if !ctx.out.json {
        println!("{line}");
    }
    Ok(())
}

/// `admin backends [open|close|stop <name>]`.
fn backends(ctx: &Ctx, command: Option<BackendsCommand>) -> Result<()> {
    let client = ctx.client()?;
    let Some(command) = command else {
        let list: Vec<BackendInfo> = client.get(backends::LIST.path)?;
        ctx.out.emit(&list, || print_backends(&list));
        return Ok(());
    };
    let (name, state) = match command {
        BackendsCommand::Open { name } => (name, BackendState::Open),
        BackendsCommand::Close { name } => (name, BackendState::Closed),
        BackendsCommand::Stop { name } => (name, BackendState::Stopped),
    };
    let info: BackendInfo = client.call(
        Method::Post,
        &backends::state_path(&name),
        &SetBackendState { state },
        None,
    )?;
    ctx.out.emit(&info, || {
        println!(
            "The backend `{}` is {}.",
            output::clean(&info.name),
            info.state
        );
        match info.state {
            BackendState::Closed => println!("It takes no new space; its spaces go on."),
            BackendState::Stopped => {
                println!("Its instances and runs are stopped; its spaces are unavailable.")
            }
            _ => {}
        }
    });
    Ok(())
}

fn print_backends(list: &[BackendInfo]) {
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|b| {
            let mut name = output::clean(&b.name);
            if b.default {
                name.push_str(" (default)");
            }
            vec![
                name,
                output::clean(&b.kind),
                b.state.to_string(),
                b.spaces.to_string(),
                b.instances.to_string(),
                if b.publishers.is_empty() {
                    "everyone".to_owned()
                } else {
                    b.publishers
                        .iter()
                        .map(|g| output::clean(g))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            ]
        })
        .collect();
    table(
        &["NAME", "KIND", "STATE", "SPACES", "INSTANCES", "PUBLISHERS"],
        &rows,
    );
    if list
        .iter()
        .any(|b| b.unknown.iter().any(|part| part == "database"))
    {
        println!(
            "The database was not read: the list may lack backends it records and the \
             configuration no longer has (`missing`)."
        );
    }
    for b in list {
        if b.testing_only {
            println!("{}: for testing only.", output::clean(&b.name));
        }
        if b.unprotected {
            println!(
                "{}: UNPROTECTED; `openseat-hub check` says what it lacks.",
                output::clean(&b.name)
            );
        }
        if let Some(warning) = &b.warning {
            println!("{}: {}", output::clean(&b.name), output::clean(warning));
        }
        if !b.unknown.is_empty() {
            let parts: Vec<String> = b.unknown.iter().map(|part| output::clean(part)).collect();
            let why: Vec<String> = b.unknown_why.iter().map(|w| output::clean(w)).collect();
            println!(
                "{}: NOT READ ({}): what they show is not known, not absent{}{}",
                output::clean(&b.name),
                parts.join(", "),
                if why.is_empty() { "." } else { "; " },
                why.join("; ")
            );
        }
        if let Some(sweep) = &b.sweep {
            for line in sweep_lines(sweep) {
                println!("{}: {line}", output::clean(&b.name));
            }
        }
        if let Some(token) = &b.api_token {
            println!("{}: {}", output::clean(&b.name), token_line(token));
        }
    }
}

/// `admin rebuilds <id> [--cancel]`.
fn show_rebuild(ctx: &Ctx, id: RebuildId, cancel: bool) -> Result<()> {
    let client = ctx.client()?;
    let rebuild: Rebuild = if cancel {
        client.call_empty(Method::Post, &cancel_path(&id))?
    } else {
        client.get(&rebuild_path(&id))?
    };
    ctx.out.emit(&rebuild, || {
        print_rebuild(&rebuild);
        if cancel && rebuild.state == RebuildState::Cancelled {
            println!("No other space is rebuilt; a deployment under way ends as it would have.");
        }
    });
    Ok(())
}

pub fn run(ctx: &Ctx, args: AdminArgs) -> Result<()> {
    match args.command {
        AdminCommand::Users { command } => users(ctx, command),
        AdminCommand::Groups { command } => groups(ctx, command),
        AdminCommand::Roles { command } => super::roles::run(ctx, command),
        AdminCommand::Galaxies { command } => super::galaxy::admin(ctx, command),
        AdminCommand::Status => status(ctx),
        AdminCommand::Backends { command } => backends(ctx, command),
        AdminCommand::Integrations { command } => super::integrations::admin(ctx, *command),
        AdminCommand::Mail { command } => super::mail::admin(ctx, command),
        AdminCommand::Rebuild {
            spaces,
            all,
            include_owner_integrations,
            to_backend,
            allow_weaker,
            image,
            no_wait,
        } => rebuild(
            ctx,
            RebuildRequest {
                spaces,
                all,
                include_owner_integrations,
                to_backend,
                allow_weaker,
                image,
            },
            no_wait,
        ),
        AdminCommand::Images => images(ctx),
        AdminCommand::Binaries => binaries(ctx),
        AdminCommand::Nodes { command: None } => nodes(ctx),
        AdminCommand::Nodes {
            command: Some(NodesCommand::Confirm { yes }),
        } => confirm_nodes(ctx, yes),
        AdminCommand::Nodes {
            command:
                Some(NodesCommand::Drain {
                    node,
                    deadline,
                    yes,
                }),
        } => drain_node(ctx, &node, deadline, yes),
        AdminCommand::Rebuilds { id, cancel } => show_rebuild(ctx, id, cancel),
        AdminCommand::Tokens { command } => {
            let client = ctx.client()?;
            match command {
                TokensCommand::List { user } => list_tokens(ctx, &client, user),
                TokensCommand::Show { id } => show_token(ctx, &client, id),
                TokensCommand::Create {
                    label,
                    scopes,
                    expires,
                    user,
                } => create_token(
                    ctx,
                    &client,
                    &CreateToken {
                        label,
                        scopes,
                        expires_at: expires.map(Expiry::at),
                        user,
                        form: TokenForm::Hub,
                    },
                ),
                TokensCommand::Revoke { id } => revoke_token(ctx, &client, id),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::REGISTER_CONNECT_TOKEN;

    #[test]
    fn the_word_on_a_connect_token_has_single_spaces() {
        assert!(!REGISTER_CONNECT_TOKEN.contains("  "));
        assert!(REGISTER_CONNECT_TOKEN.contains("RStudio (rsconnect::connectApiUser), Posit"));
    }
}
