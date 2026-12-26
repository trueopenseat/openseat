//! `admin roles`: the roles of the server, of spaces and of galaxies, and the
//! permission catalogue they are made from (design `roles.md`, §8).

use super::{Ctx, parse_word};
use crate::client::Client;
use crate::output::{self, Failure, Result, opt, table};
use openseat_types::api::roles::{
    self, CreateRole, DeleteRoleQuery, Moved, PermissionOut, Role, RoleFollower, RoleHolders,
    RoleListQuery, UpdateRole, role_path,
};
use openseat_types::api::{Method, Page};
use openseat_types::permissions::{Kind, RoleKind};
use std::collections::{BTreeMap, BTreeSet};

#[derive(clap::Subcommand)]
pub enum RolesCommand {
    /// List the roles, with how many permissions each holds and who holds
    /// it.
    List {
        /// Only roles of this kind: server, space or galaxy.
        #[arg(long, value_parser = parse_word::<RoleKind>)]
        kind: Option<RoleKind>,
    },
    /// Show one role: its permissions with their descriptions, its reach
    /// and every-space role or its space role, and who holds it.
    Show {
        name: String,
        /// server, space or galaxy. Needed for a name that several kinds
        /// have, such as `viewer`.
        #[arg(long, value_parser = parse_word::<RoleKind>)]
        kind: Option<RoleKind>,
    },
    /// Make a role.
    Create {
        name: String,
        /// server, space or galaxy.
        #[arg(long, value_parser = parse_word::<RoleKind>)]
        kind: RoleKind,
        /// A permission the role holds; may be repeated.
        #[arg(long = "permission", value_name = "PERMISSION")]
        permissions: Vec<String>,
        /// Start from the permissions of this role of the same kind.
        #[arg(long, value_name = "ROLE")]
        from: Option<String>,
        /// A server role's reach: the space role that bounds what it may
        /// hold in a space, or `*`. The space role `viewer` when absent.
        #[arg(long, value_name = "ROLE")]
        reach: Option<String>,
        /// A server role's every-space role: the space role it gives in
        /// every space, private ones too. Read permissions only.
        #[arg(long, value_name = "ROLE")]
        every_space: Option<String>,
        /// A galaxy role's space role: the space role it gives in every
        /// space of the galaxy.
        #[arg(long, value_name = "ROLE")]
        space_role: Option<String>,
        #[arg(long, value_name = "TEXT")]
        description: Option<String>,
    },
    /// Change a role. It shows what changes and who it reaches, then asks.
    Edit {
        name: String,
        /// server, space or galaxy. Needed for a name that several kinds
        /// have.
        #[arg(long, value_parser = parse_word::<RoleKind>)]
        kind: Option<RoleKind>,
        /// A permission to add; may be repeated.
        #[arg(long = "add", value_name = "PERMISSION")]
        add: Vec<String>,
        /// A permission to remove; may be repeated.
        #[arg(long = "remove", value_name = "PERMISSION")]
        remove: Vec<String>,
        /// A new name. A role that comes with the Hub keeps its name.
        #[arg(long, value_name = "NAME")]
        rename: Option<String>,
        #[arg(long, value_name = "ROLE")]
        reach: Option<String>,
        #[arg(long, value_name = "ROLE", conflicts_with = "no_every_space")]
        every_space: Option<String>,
        /// Take the every-space role away.
        #[arg(long)]
        no_every_space: bool,
        /// The space role a galaxy role gives in every space of the galaxy.
        #[arg(long, value_name = "ROLE", conflicts_with = "no_space_role")]
        space_role: Option<String>,
        /// Take a galaxy role's space role away.
        #[arg(long)]
        no_space_role: bool,
        #[arg(long, value_name = "TEXT")]
        description: Option<String>,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
    /// Delete a role. Without `--replace-with`, a role that is held is
    /// refused.
    Delete {
        name: String,
        /// server, space or galaxy. Needed for a name that several kinds
        /// have.
        #[arg(long, value_parser = parse_word::<RoleKind>)]
        kind: Option<RoleKind>,
        /// A role of the same kind that takes everything that holds this
        /// one.
        #[arg(long, value_name = "ROLE")]
        replace_with: Option<String>,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
    /// The permissions a role may hold, by kind, with their class and
    /// description.
    Permissions,
}

fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// `1 account, 2 groups, 3 rules`: the holders, or `2 members in 1 galaxy`
/// for a galaxy role that somebody holds.
fn accounts_text(held: &RoleHolders) -> String {
    if held.members > 0 {
        return format!(
            "{} in {}",
            plural(held.members, "member", "members"),
            plural(held.galaxies, "galaxy", "galaxies")
        );
    }
    format!(
        "{}, {}, {}",
        plural(held.users, "account", "accounts"),
        plural(held.groups, "group", "groups"),
        plural(held.rules, "rule", "rules")
    )
}

/// `, 2 tokens` when tokens follow the role, else nothing.
fn tokens_suffix(held: &RoleHolders) -> String {
    match held.tokens {
        0 => String::new(),
        n => format!(", {}", plural(n, "token", "tokens")),
    }
}

fn holders_text(held: &RoleHolders) -> String {
    format!("{}{}", accounts_text(held), tokens_suffix(held))
}

/// The tokens that follow a role, one a line; `count` is how many there
/// are, which may be more than the Hub lists.
fn follower_lines(tokens: &[RoleFollower], count: u64) -> Vec<String> {
    let mut lines: Vec<String> = tokens
        .iter()
        .map(|t| {
            format!(
                "  {}  {}  {}",
                t.id,
                output::clean(&t.user),
                output::clean(&t.label)
            )
        })
        .collect();
    let listed = tokens.len() as u64;
    if listed > 0 && count > listed {
        lines.push(format!("  and {} more", count - listed));
    }
    lines
}

/// Says on standard error, before a question, which tokens follow the role.
/// The count is in `holders`, for who may read users; the list is for who
/// may manage tokens. A credential with neither is told that it cannot see
/// how many there are.
fn warn_of_tokens(role: &Role, what: &str) {
    let count = match (&role.holders, &role.followers) {
        (Some(holders), _) => holders.tokens,
        (None, Some(followers)) => followers.len() as u64,
        (None, None) => {
            let then = if what == "change" {
                "change with it"
            } else {
                "will be revoked"
            };
            eprintln!("Tokens that name this role {then}; this credential cannot see how many.");
            return;
        }
    };
    if count == 0 {
        return;
    }
    let (noun, verb) = if count == 1 {
        ("token", if what == "change" { "follows" } else { "is" })
    } else {
        ("tokens", if what == "change" { "follow" } else { "are" })
    };
    let listed = role.followers.as_deref().unwrap_or_default();
    let end = if listed.is_empty() { '.' } else { ':' };
    if what == "change" {
        eprintln!("{count} {noun} {verb} this role and change with it.");
    } else {
        eprintln!("{count} {noun} {verb} scoped to this role and will be revoked{end}");
    }
    for line in follower_lines(listed, count) {
        eprintln!("{line}");
    }
}

/// `1 account, 2 groups and 3 rules`, or `3 members` of galaxies that held a
/// galaxy role.
fn moved_text(moved: &Moved) -> String {
    if moved.members > 0 {
        return plural(moved.members, "member", "members");
    }
    format!(
        "{}, {} and {}",
        plural(moved.users, "account", "accounts"),
        plural(moved.groups, "group", "groups"),
        plural(moved.rules, "rule", "rules")
    )
}

fn catalogue(client: &Client) -> Result<Vec<PermissionOut>> {
    let page: Page<PermissionOut> = client.get(roles::PERMISSIONS.path)?;
    Ok(page.items)
}

fn descriptions(client: &Client) -> Result<BTreeMap<String, String>> {
    Ok(catalogue(client)?
        .into_iter()
        .map(|p| (p.name, p.description))
        .collect())
}

/// The kind of the role, for a request that names it. A role of a kind this
/// program does not know is listed, but nothing more can be asked about it.
fn known_kind(role: &Role) -> Result<RoleKind> {
    role.kind.known().ok_or_else(|| {
        Failure::usage(format!(
            "`{}` is a role of the kind `{}`, which this `openseat` does not know. Use the \
             release of the Hub.",
            output::clean(&role.name),
            output::clean(role.kind.word())
        ))
    })
}

/// The role of this name: of the kind given, or of the only kind that has
/// the name.
fn resolve(client: &Client, name: &str, kind: Option<RoleKind>) -> Result<Role> {
    if let Some(kind) = kind {
        return client.get(&role_path(kind, name));
    }
    let page: Page<Role> = client.get(roles::LIST.path)?;
    let mut found: Vec<Role> = page.items.into_iter().filter(|r| r.name == name).collect();
    match found.len() {
        0 => Err(Failure::usage(format!(
            "there is no role named `{}`; `openseat admin roles list` lists them",
            output::clean(name)
        ))),
        // The list does not name the tokens that follow a role; the role's
        // own answer does.
        1 => {
            let role = found.remove(0);
            client.get(&role_path(known_kind(&role)?, &role.name))
        }
        _ => Err(Failure::usage(ambiguous(name, &found))),
    }
}

/// `a`, `a and b`, `a, b and c`.
fn listed(words: &[String], last: &str) -> String {
    match words {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., end] => format!("{} {last} {end}", first.join(", ")),
    }
}

/// What a name says that roles of several kinds have: each of the kinds. A
/// kind that this program does not know cannot be asked for.
fn ambiguous(name: &str, found: &[Role]) -> String {
    let kinds: Vec<String> = found
        .iter()
        .map(|r| match r.kind.known() {
            Some(kind) => format!("a {} role", roles::kind_word(kind)),
            None => format!("a role of the kind `{}`", output::clean(r.kind.word())),
        })
        .collect();
    let options: Vec<String> = found
        .iter()
        .filter_map(|r| r.kind.known())
        .map(|kind| format!("`--kind {}`", roles::kind_word(kind)))
        .collect();
    let (name, kinds) = (output::clean(name), listed(&kinds, "and"));
    if options.is_empty() {
        return format!(
            "`{name}` is {kinds}, which this `openseat` does not know. Use the release of the Hub."
        );
    }
    format!(
        "`{name}` is {kinds}. Say which with {}.",
        listed(&options, "or")
    )
}

fn print_role(role: &Role, described: &BTreeMap<String, String>) {
    println!("role:        {}", output::clean(&role.name));
    println!("kind:        {}", output::clean(role.kind.word()));
    if !role.description.is_empty() {
        println!("description: {}", output::clean(&role.description));
    }
    println!("revision:    {}", role.revision);
    if role.locked {
        println!("It holds every permission and cannot be changed.");
    } else if role.seeded {
        println!("It comes with the Hub: it keeps its name and is not deleted.");
    }
    if role.kind.known() == Some(RoleKind::Server) {
        println!("reach:       {}", output::clean(&opt(role.reach.as_ref())));
        println!(
            "every space: {}",
            output::clean(&opt(role.every_space.as_ref()))
        );
    }
    if role.kind.known() == Some(RoleKind::Galaxy) {
        println!(
            "space role:  {}",
            output::clean(&opt(role.space_role.as_ref()))
        );
    }
    if let Some(held) = &role.holders {
        let mut text = accounts_text(held);
        if held.rules > 0 {
            text.push_str(&format!(" in {}", plural(held.spaces, "space", "spaces")));
        }
        text.push_str(&tokens_suffix(held));
        println!("holders:     {text}");
    }
    println!("permissions:");
    if role.permissions.iter().any(|p| p == "*") {
        println!("  all");
    }
    for name in role.permissions.iter().filter(|p| *p != "*") {
        let text = described.get(name).map_or("", String::as_str);
        println!("  {}  {}", output::clean(name), output::clean(text));
    }
    if let Some(tokens) = role.followers.as_ref().filter(|t| !t.is_empty()) {
        println!("tokens:");
        let count = role.holders.as_ref().map_or(0, |h| h.tokens);
        for line in follower_lines(tokens, count) {
            println!("{line}");
        }
    }
}

fn list(ctx: &Ctx, kind: Option<RoleKind>) -> Result<()> {
    let client = ctx.client()?;
    let page: Page<Role> = client.get(&format!(
        "{}{}",
        roles::LIST.path,
        RoleListQuery { kind }.to_query()
    ))?;
    ctx.out.emit(&page, || {
        let rows: Vec<_> = page
            .items
            .iter()
            .map(|r| {
                vec![
                    r.name.clone(),
                    r.kind.word().to_owned(),
                    if r.permissions.iter().any(|p| p == "*") {
                        "all".to_owned()
                    } else {
                        r.permissions.len().to_string()
                    },
                    r.holders
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), holders_text),
                ]
            })
            .collect();
        table(&["NAME", "KIND", "PERMISSIONS", "HOLDERS"], &rows);
    });
    Ok(())
}

fn show(ctx: &Ctx, name: &str, kind: Option<RoleKind>) -> Result<()> {
    let client = ctx.client()?;
    let role = resolve(&client, name, kind)?;
    let described = descriptions(&client)?;
    ctx.out.emit(&role, || print_role(&role, &described));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create(
    ctx: &Ctx,
    name: String,
    kind: RoleKind,
    permissions: Vec<String>,
    from: Option<String>,
    reach: Option<String>,
    every_space: Option<String>,
    space_role: Option<String>,
    description: Option<String>,
) -> Result<()> {
    let client = ctx.client()?;
    let mut set: BTreeSet<String> = permissions.into_iter().collect();
    if let Some(from) = from {
        let base: Role = client.get(&role_path(kind, &from))?;
        if base.permissions.iter().any(|p| p == "*") {
            return Err(Failure::usage(format!(
                "`{}` holds every permission, so there is no set to start from; name the \
                 permissions with `--permission`",
                output::clean(&from)
            )));
        }
        set.extend(base.permissions);
    }
    let body = CreateRole {
        kind,
        name,
        description: description.unwrap_or_default(),
        permissions: set.into_iter().collect(),
        reach,
        every_space,
        space_role,
    };
    // Before the role is made: a failure here must not follow a made role.
    let described = descriptions(&client)?;
    let made: Role = client.call(Method::Post, roles::CREATE.path, &body, None)?;
    ctx.out.emit(&made, || print_role(&made, &described));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn edit(
    ctx: &Ctx,
    name: &str,
    kind: Option<RoleKind>,
    add: Vec<String>,
    remove: Vec<String>,
    rename: Option<String>,
    reach: Option<String>,
    every_space: Option<String>,
    no_every_space: bool,
    space_role: Option<String>,
    no_space_role: bool,
    description: Option<String>,
    yes: bool,
) -> Result<()> {
    let client = ctx.client()?;
    let role = resolve(&client, name, kind)?;
    if role.locked {
        return Err(Failure::usage(format!(
            "`{}` holds every permission and cannot be changed. To give less, make another role.",
            output::clean(&role.name)
        )));
    }
    let described = descriptions(&client)?;
    let held: BTreeSet<String> = role.permissions.iter().cloned().collect();
    let mut now = held.clone();
    for name in &add {
        if !described.contains_key(name) {
            return Err(Failure::usage(format!(
                "`{}` is not a permission; `openseat admin roles permissions` lists them",
                output::clean(name)
            )));
        }
        now.insert(name.clone());
    }
    for name in &remove {
        if !held.contains(name) {
            return Err(Failure::usage(format!(
                "`{}` does not hold `{}`",
                output::clean(&role.name),
                output::clean(name)
            )));
        }
        now.remove(name);
    }
    let sets_every = every_space.is_some() || no_every_space;
    let sets_space_role = space_role.is_some() || no_space_role;
    if add.is_empty()
        && remove.is_empty()
        && rename.is_none()
        && reach.is_none()
        && !sets_every
        && !sets_space_role
        && description.is_none()
    {
        return Err(Failure::usage(
            "nothing to change: say what with `--add`, `--remove`, `--rename`, `--reach`, \
             `--every-space`, `--no-every-space`, `--space-role`, `--no-space-role` or \
             `--description`",
        ));
    }
    let mut lines: Vec<String> = Vec::new();
    let mut say = |text: &str| lines.push(text.to_owned());
    say(&format!(
        "The {} role `{}`:",
        output::clean(role.kind.word()),
        output::clean(&role.name)
    ));
    for name in now.difference(&held) {
        say(&format!(
            "  + {}  {}",
            output::clean(name),
            output::clean(described.get(name).map_or("", String::as_str))
        ));
    }
    for name in held.difference(&now) {
        say(&format!(
            "  - {}  {}",
            output::clean(name),
            output::clean(described.get(name).map_or("", String::as_str))
        ));
    }
    if let Some(new) = &rename {
        say(&format!(
            "  name: {} -> {}",
            output::clean(&role.name),
            output::clean(new)
        ));
    }
    if let Some(new) = &reach {
        say(&format!(
            "  reach: {} -> {}",
            output::clean(&opt(role.reach.as_ref())),
            output::clean(new)
        ));
    }
    if sets_every {
        say(&format!(
            "  every space: {} -> {}",
            output::clean(&opt(role.every_space.as_ref())),
            output::clean(every_space.as_deref().unwrap_or("-"))
        ));
    }
    if sets_space_role {
        say(&format!(
            "  space role: {} -> {}",
            output::clean(&opt(role.space_role.as_ref())),
            output::clean(space_role.as_deref().unwrap_or("-"))
        ));
    }
    if let Some(held) = &role.holders {
        let spaces = match held.members {
            0 => format!(" in {}", plural(held.spaces, "space", "spaces")),
            _ => String::new(),
        };
        say(&format!("It reaches {}{spaces}.", accounts_text(held)));
    }
    for line in &lines {
        ctx.out.progress(line);
    }
    warn_of_tokens(&role, "change");
    if !yes && !output::confirm("Change the role?") {
        return Err(Failure::usage("not confirmed; nothing was changed"));
    }
    let body = UpdateRole {
        name: rename,
        description,
        permissions: (!add.is_empty() || !remove.is_empty()).then(|| now.into_iter().collect()),
        reach,
        every_space: if no_every_space {
            Some(None)
        } else {
            every_space.map(Some)
        },
        space_role: if no_space_role {
            Some(None)
        } else {
            space_role.map(Some)
        },
    };
    let edited: Role = client.call(
        Method::Patch,
        &role_path(known_kind(&role)?, &role.name),
        &body,
        Some(role.revision),
    )?;
    ctx.out.emit(&edited, || print_role(&edited, &described));
    Ok(())
}

fn delete(
    ctx: &Ctx,
    name: &str,
    kind: Option<RoleKind>,
    replace_with: Option<String>,
    yes: bool,
) -> Result<()> {
    let client = ctx.client()?;
    let role = resolve(&client, name, kind)?;
    if let Some(held) = &role.holders {
        ctx.out.progress(&format!(
            "The {} role `{}` is held by {}.",
            output::clean(role.kind.word()),
            output::clean(&role.name),
            holders_text(held)
        ));
    }
    if let Some(to) = &replace_with {
        ctx.out
            .progress(&format!("They move to `{}`.", output::clean(to)));
    }
    warn_of_tokens(&role, "delete");
    if !yes && !output::confirm("Delete the role? This cannot be undone.") {
        return Err(Failure::usage("not confirmed; nothing was deleted"));
    }
    let query = DeleteRoleQuery {
        replace_with: replace_with.clone(),
    };
    let path = format!(
        "{}{}",
        role_path(known_kind(&role)?, &role.name),
        query.to_query()
    );
    let moved: Moved = client.call_empty(Method::Delete, &path)?;
    ctx.out.emit(&moved, || {
        print!("Deleted the role `{}`.", output::clean(&role.name));
        match &replace_with {
            Some(to) => println!(" Moved {} to `{}`.", moved_text(&moved), output::clean(to)),
            None => println!(),
        }
        if moved.revoked_count > 0 {
            println!(
                "Revoked {}.",
                plural(moved.revoked_count, "token", "tokens")
            );
        }
    });
    Ok(())
}

fn permissions(ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    let mut all = catalogue(&client)?;
    // Server permissions first, then space permissions, the account's and the
    // galaxies', then kinds of a later release; inside a kind, the order of
    // the catalogue.
    all.sort_by_key(|p| match p.kind.known() {
        Some(Kind::Server) => 0,
        Some(Kind::Space) => 1,
        Some(Kind::Account) => 2,
        Some(Kind::Galaxy) => 3,
        None => 4,
    });
    ctx.out.emit(&all, || {
        let rows: Vec<_> = all
            .iter()
            .map(|p| {
                vec![
                    p.name.clone(),
                    output::word(&p.kind),
                    output::word(&p.class),
                    p.description.clone(),
                ]
            })
            .collect();
        table(&["PERMISSION", "KIND", "CLASS", "DESCRIPTION"], &rows);
    });
    Ok(())
}

pub fn run(ctx: &Ctx, command: RolesCommand) -> Result<()> {
    match command {
        RolesCommand::List { kind } => list(ctx, kind),
        RolesCommand::Show { name, kind } => show(ctx, &name, kind),
        RolesCommand::Create {
            name,
            kind,
            permissions,
            from,
            reach,
            every_space,
            space_role,
            description,
        } => create(
            ctx,
            name,
            kind,
            permissions,
            from,
            reach,
            every_space,
            space_role,
            description,
        ),
        RolesCommand::Edit {
            name,
            kind,
            add,
            remove,
            rename,
            reach,
            every_space,
            no_every_space,
            space_role,
            no_space_role,
            description,
            yes,
        } => edit(
            ctx,
            &name,
            kind,
            add,
            remove,
            rename,
            reach,
            every_space,
            no_every_space,
            space_role,
            no_space_role,
            description,
            yes,
        ),
        RolesCommand::Delete {
            name,
            kind,
            replace_with,
            yes,
        } => delete(ctx, &name, kind, replace_with, yes),
        RolesCommand::Permissions => permissions(ctx),
    }
}
