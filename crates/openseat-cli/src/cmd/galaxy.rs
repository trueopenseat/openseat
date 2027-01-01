//! `galaxy`: galaxies, their members and volumes (design `galaxies.md`, part A §8).

use super::Ctx;
use super::admin::{confirm_delete, update, update_part};
use super::space::PrincipalArg;
use super::volume::{self, VolumeCommand};
use crate::bundle::human_size;
use crate::client::{Auth, Client, Payload};
use crate::output::{self, Failure, Result, table, word};
use openseat_types::api::galaxies::{
    CreateGalaxy, Galaxy, GalaxyMember, PutBounds, PutMember, UpdateGalaxy, bounds_path,
};
use openseat_types::api::{Method, Page, PageQuery, PrincipalKind, fill};
use openseat_types::error::{ErrorCode, Fault};
use openseat_types::galaxies::GalaxyName;
use openseat_types::units::ByteSize;

const GALAXIES: &str = "/api/v1/galaxies";
const GALAXY: &str = "/api/v1/galaxies/{galaxy}";
const MEMBERS: &str = "/api/v1/galaxies/{galaxy}/members";
const MEMBER: &str = "/api/v1/galaxies/{galaxy}/members/{kind}/{name}";

#[derive(clap::Args)]
pub struct GalaxyArgs {
    #[command(subcommand)]
    command: GalaxyCommand,
}

#[derive(clap::Subcommand)]
enum GalaxyCommand {
    /// Make a galaxy, with its first owner. Needs a token from
    /// `openseat login --admin`, or one whose scope has the entry
    /// `server.galaxies.create`; an ordinary sign-in gives neither.
    Create {
        /// 3 to 40 lower-case letters, digits and single hyphens. It never
        /// changes.
        #[arg(value_name = "GALAXY")]
        name: GalaxyName,
        /// At most 100 characters.
        #[arg(long, value_name = "TEXT")]
        title: Option<String>,
        /// At most 1000 characters.
        #[arg(long, value_name = "TEXT")]
        description: Option<String>,
        /// The account that owns the galaxy first; you when absent.
        #[arg(long, value_name = "USER")]
        owner: Option<String>,
    },
    /// List the galaxies you may open.
    List,
    /// Show one galaxy: its bounds and what it has, what you may do in it,
    /// its members and its volumes.
    Show {
        #[arg(value_name = "GALAXY")]
        name: GalaxyName,
    },
    /// Change the title or the description of a galaxy.
    Edit {
        #[arg(value_name = "GALAXY")]
        name: GalaxyName,
        #[command(flatten)]
        change: EditArg,
    },
    /// Delete a galaxy that has no spaces and no volumes.
    Delete {
        #[arg(value_name = "GALAXY")]
        name: GalaxyName,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
    /// List, add, change or remove the members of a galaxy.
    Members {
        #[command(subcommand)]
        command: MembersCommand,
    },
    /// The volumes that the spaces of a galaxy share: list, make, change,
    /// delete, restore, mount or unmount them.
    Volume {
        #[command(subcommand)]
        command: VolumeCommand,
    },
}

#[derive(clap::Args)]
#[group(required = true, multiple = true)]
struct EditArg {
    /// The new title.
    #[arg(long, value_name = "TEXT")]
    title: Option<String>,
    /// The new description; an empty one clears it.
    #[arg(long, value_name = "TEXT")]
    description: Option<String>,
}

#[derive(clap::Subcommand)]
enum MembersCommand {
    /// List the members: accounts and groups, each with its galaxy role.
    List {
        #[arg(value_name = "GALAXY")]
        galaxy: GalaxyName,
    },
    /// Make a user or a group a member. Refused for one that is a member.
    Add {
        #[arg(value_name = "GALAXY")]
        galaxy: GalaxyName,
        #[command(flatten)]
        principal: PrincipalArg,
        /// The galaxy role: owner, admin, publisher, member or one an
        /// administrator made.
        #[arg(long)]
        role: String,
    },
    /// Give a member another galaxy role.
    Role {
        #[arg(value_name = "GALAXY")]
        galaxy: GalaxyName,
        #[command(flatten)]
        principal: PrincipalArg,
        /// The galaxy role.
        #[arg(long)]
        role: String,
    },
    /// Remove a member. The last account that is an owner itself stays.
    Remove {
        #[arg(value_name = "GALAXY")]
        galaxy: GalaxyName,
        #[command(flatten)]
        principal: PrincipalArg,
    },
}

/// The path of a template. An argument that is empty, such as a member's
/// name, has no path.
fn path(template: &str, args: &[&str]) -> Result<String> {
    fill(template, args).ok_or_else(|| Failure::usage("a name is empty"))
}

fn print_members(members: &[GalaxyMember]) {
    let rows: Vec<_> = members
        .iter()
        .map(|m| vec![word(&m.kind), m.name.clone(), m.role.clone()])
        .collect();
    table(&["KIND", "NAME", "ROLE"], &rows);
}

fn print_galaxy(galaxy: &Galaxy) {
    let (has, bounds) = (&galaxy.counts, &galaxy.bounds);
    println!("galaxy:      {}", galaxy.name);
    println!("title:       {}", output::clean(&galaxy.title));
    if !galaxy.description.is_empty() {
        println!("description: {}", output::clean(&galaxy.description));
    }
    println!("revision:    {}", galaxy.revision);
    println!("created:     {}", galaxy.created_at);
    println!(
        "spaces:      {} of at most {}",
        has.spaces, bounds.max_spaces
    );
    println!(
        "volumes:     {} of at most {}",
        has.volumes, bounds.max_volumes
    );
    println!(
        "storage:     {} of at most {}",
        human_size(has.quota_used),
        human_size(bounds.volume_quota)
    );
    let may = galaxy.my_galaxy_permissions.join(", ");
    println!(
        "you may:     {}",
        if may.is_empty() {
            "-".to_owned()
        } else {
            output::clean(&may)
        }
    );
}

fn members_of(client: &Client, galaxy: &GalaxyName) -> Result<Vec<GalaxyMember>> {
    client.get(&path(MEMBERS, &[galaxy.as_str()])?)
}

/// The member that is this user or group, if it is one.
fn find_member(
    client: &Client,
    galaxy: &GalaxyName,
    kind: PrincipalKind,
    name: &str,
) -> Result<Option<GalaxyMember>> {
    let members = members_of(client, galaxy)?;
    Ok(members
        .into_iter()
        .find(|m| m.kind.known() == Some(kind) && m.name == name))
}

fn not_a_member(galaxy: &GalaxyName, kind: PrincipalKind, name: &str, next: &str) -> Failure {
    Failure::usage(format!(
        "the {} `{}` is not a member of `{galaxy}`. {next}",
        word(&kind),
        output::clean(name)
    ))
}

/// Gives the role to who has `revision` as a member, `0` for who is none.
/// The Hub refuses it with `conflict.revision` when that is no longer so, and
/// the command ends: whoever asked decided on what was there before.
fn put_member(
    ctx: &Ctx,
    client: &Client,
    galaxy: &GalaxyName,
    kind: PrincipalKind,
    name: &str,
    role: String,
    revision: i64,
) -> Result<()> {
    let member: GalaxyMember = client.call(
        Method::Put,
        &path(MEMBER, &[galaxy.as_str(), &word(&kind), name])?,
        &PutMember { role },
        Some(revision),
    )?;
    ctx.out.emit(&member, || {
        println!(
            "The {} `{}` is now `{}` in the galaxy `{galaxy}`.",
            output::clean(&word(&member.kind)),
            output::clean(&member.name),
            output::clean(&member.role)
        );
    });
    Ok(())
}

fn members(ctx: &Ctx, client: &Client, command: MembersCommand) -> Result<()> {
    match command {
        MembersCommand::List { galaxy } => {
            let members = members_of(client, &galaxy)?;
            ctx.out.emit(&members, || print_members(&members));
            Ok(())
        }
        MembersCommand::Add {
            galaxy,
            principal,
            role,
        } => {
            let (kind, name) = principal.principal();
            // The Hub refuses it too; here the refusal says what to do.
            if let Some(member) = find_member(client, &galaxy, kind, &name)? {
                return Err(Failure::usage(format!(
                    "the {} `{}` is already a member of `{galaxy}`, as `{}`. To change its role, \
                     use `openseat galaxy members role`",
                    word(&kind),
                    output::clean(&name),
                    output::clean(&member.role)
                )));
            }
            put_member(ctx, client, &galaxy, kind, &name, role, 0)
        }
        MembersCommand::Role {
            galaxy,
            principal,
            role,
        } => {
            let (kind, name) = principal.principal();
            let Some(member) = find_member(client, &galaxy, kind, &name)? else {
                let next = "To add it, use `openseat galaxy members add`";
                return Err(not_a_member(&galaxy, kind, &name, next));
            };
            put_member(ctx, client, &galaxy, kind, &name, role, member.revision)
        }
        MembersCommand::Remove { galaxy, principal } => {
            let (kind, name) = principal.principal();
            let Some(member) = find_member(client, &galaxy, kind, &name)? else {
                let next = "`openseat galaxy members list` lists them";
                return Err(not_a_member(&galaxy, kind, &name, next));
            };
            client.send(
                Method::Delete,
                &path(MEMBER, &[galaxy.as_str(), &word(&kind), &name])?,
                Payload::Empty,
                Some(member.revision),
                Auth::Token,
            )?;
            ctx.out.emit(&serde_json::json!({ "removed": member }), || {
                println!(
                    "The {} `{}` is no longer a member of the galaxy `{galaxy}`.",
                    word(&kind),
                    output::clean(&name)
                );
            });
            Ok(())
        }
    }
}

fn list_path(limit: u32, after: Option<String>) -> String {
    let query = PageQuery {
        limit: Some(limit),
        after,
    };
    format!("{GALAXIES}{}", query.to_query())
}

fn dispatch(ctx: &Ctx, client: &Client, command: GalaxyCommand) -> Result<()> {
    let galaxy: Galaxy = match command {
        GalaxyCommand::Create {
            name,
            title,
            description,
            owner,
        } => {
            let body = CreateGalaxy {
                name,
                title,
                description,
                owner,
            };
            client.call(Method::Post, GALAXIES, &body, None)?
        }
        GalaxyCommand::List => {
            let page: Page<Galaxy> = client.list_all(|after| list_path(200, after))?;
            ctx.out.emit(&page, || {
                let rows: Vec<_> = page
                    .items
                    .iter()
                    .map(|g| {
                        vec![
                            g.name.to_string(),
                            g.title.clone(),
                            g.counts.spaces.to_string(),
                            g.counts.volumes.to_string(),
                        ]
                    })
                    .collect();
                table(&["NAME", "TITLE", "SPACES", "VOLUMES"], &rows);
            });
            return Ok(());
        }
        GalaxyCommand::Show { name } => {
            let galaxy: Galaxy = client.get(&path(GALAXY, &[name.as_str()])?)?;
            let members = members_of(client, &name)?;
            // A Hub of an earlier release has no volumes to list.
            let volumes = match volume::volumes_of(client, &name) {
                Err(Failure::Api(e)) if e.code == ErrorCode::RequestNotFound => None,
                read => Some(read?),
            };
            let mut shown = serde_json::json!({ "galaxy": galaxy, "members": members });
            if let Some(volumes) = &volumes {
                shown["volumes"] = serde_json::json!(volumes);
            }
            ctx.out.emit(&shown, || {
                print_galaxy(&galaxy);
                println!("members:");
                print_members(&members);
                if let Some(volumes) = volumes.as_ref().filter(|v| !v.is_empty()) {
                    println!("volumes:");
                    volume::print_volumes(volumes);
                }
            });
            return Ok(());
        }
        GalaxyCommand::Edit { name, change } => update(
            client,
            Method::Patch,
            &path(GALAXY, &[name.as_str()])?,
            |g: &Galaxy| g.revision,
            |_| {
                Ok(UpdateGalaxy {
                    title: change.title.clone(),
                    description: change.description.clone(),
                })
            },
        )?,
        GalaxyCommand::Delete { name, yes } => {
            let path = path(GALAXY, &[name.as_str()])?;
            // Read first: a galaxy that does not exist needs no
            // confirmation, and a change after the question is a conflict.
            let galaxy: Galaxy = client.get(&path)?;
            confirm_delete(&format!("the galaxy `{name}`"), yes)?;
            client.send(
                Method::Delete,
                &path,
                Payload::Empty,
                Some(galaxy.revision),
                Auth::Token,
            )?;
            let what = format!("galaxy {name}");
            ctx.out.emit(&serde_json::json!({ "deleted": what }), || {
                println!("Deleted {what}.");
            });
            return Ok(());
        }
        GalaxyCommand::Members { command } => return members(ctx, client, command),
        GalaxyCommand::Volume { command } => return volume::run(ctx, client, command),
    };
    ctx.out.emit(&galaxy, || print_galaxy(&galaxy));
    Ok(())
}

/// What a refusal says when the Hub is older than galaxies: it answers
/// `request.not_found` at every address of them. A Hub that has galaxies
/// answers that code too, for an account that is not there, so the list is
/// asked for before the refusal is changed.
pub(super) fn explain(client: &Client, failure: Failure) -> Failure {
    let absent = |f: &Failure| matches!(f, Failure::Api(e) if e.code == ErrorCode::RequestNotFound);
    if !absent(&failure) {
        return failure;
    }
    match client.get::<serde_json::Value>(&list_path(1, None)) {
        Err(Failure::Api(mut body)) if body.code == ErrorCode::RequestNotFound => {
            body.message = "this Hub has no galaxies: its release is older than they are, so its \
                            operator has to upgrade it"
                .into();
            body.fault = Fault::Operator;
            Failure::Api(body)
        }
        _ => failure,
    }
}

/// `admin galaxies`.
#[derive(clap::Subcommand)]
pub(super) enum AdminGalaxiesCommand {
    /// Set how much a galaxy may have; a bound that is not named is kept. A
    /// bound below what the galaxy has takes nothing away: it refuses what
    /// would be new. `openseat galaxy show` prints the bounds.
    Bounds {
        #[arg(value_name = "GALAXY")]
        name: GalaxyName,
        #[command(flatten)]
        bounds: BoundsArg,
    },
}

#[derive(clap::Args)]
#[group(required = true, multiple = true)]
pub(super) struct BoundsArg {
    /// The most spaces.
    #[arg(long, value_name = "N")]
    max_spaces: Option<u32>,
    /// The most volumes.
    #[arg(long, value_name = "N")]
    max_volumes: Option<u32>,
    /// The most that the quotas of its volumes add up to, for example
    /// `200GiB`; `0B` for no volumes.
    #[arg(long, value_name = "SIZE")]
    volume_quota: Option<ByteSize>,
}

pub(super) fn admin(ctx: &Ctx, command: AdminGalaxiesCommand) -> Result<()> {
    let AdminGalaxiesCommand::Bounds { name, bounds } = command;
    let client = ctx.client()?;
    client.require_galaxies()?;
    let set = PutBounds {
        max_spaces: bounds.max_spaces,
        max_volumes: bounds.max_volumes,
        volume_quota: bounds.volume_quota.map(ByteSize::as_bytes),
    };
    let galaxy = update_part(
        &client,
        &path(GALAXY, &[name.as_str()])?,
        Method::Put,
        &bounds_path(&name),
        |g: &Galaxy| g.revision,
        |_| Ok(set),
    )
    .map_err(|failure| explain(&client, failure))?;
    ctx.out.emit(&galaxy, || print_galaxy(&galaxy));
    Ok(())
}

pub fn run(ctx: &Ctx, args: GalaxyArgs) -> Result<()> {
    let client = ctx.client()?;
    client.require_galaxies()?;
    dispatch(ctx, &client, args.command).map_err(|failure| explain(&client, failure))
}
