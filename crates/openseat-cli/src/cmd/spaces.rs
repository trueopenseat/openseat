//! `spaces`: moving a space into a galaxy and out of it (design
//! `galaxies.md`, part A §8, GX-17 and GX-18).
//!
//! What the questions say ends and stays is what the Hub's `move_space`
//! does; whoever changes one changes the other.

use super::Ctx;
use super::galaxy::explain;
use super::space::print_rules;
use crate::client::{Auth, Client, Payload};
use crate::output::{self, Failure, Result, opt, table, word};
use openseat_types::api::Method;
use openseat_types::api::galaxies::{
    self, Accepted, Galaxy, NoFields, Offer, PutOffer, Stays, accept_path, adopt_path,
    decline_path, galaxy_path, offer_path, space_offers_path,
};
use openseat_types::api::sources::Source;
use openseat_types::api::spaces::{Space, space_path};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::galaxies::{GalaxyName, OwnerKind};
use openseat_types::id::SpaceName;

#[derive(clap::Args)]
pub struct SpacesArgs {
    #[command(subcommand)]
    command: SpacesCommand,
}

#[derive(clap::Subcommand)]
enum SpacesCommand {
    /// Move a space into a galaxy, which owns it from then on. For the
    /// account that owns the space, or an administrator. Says what ends and
    /// what stays, and asks first.
    Move {
        #[arg(value_name = "SPACE")]
        space: SpaceName,
        /// The galaxy that gets the space.
        #[arg(long, value_name = "GALAXY")]
        to_galaxy: GalaxyName,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
    /// Offer a galaxy's space to an account, which has seven days to accept
    /// it and owns the space then.
    Offer {
        #[arg(value_name = "SPACE")]
        space: SpaceName,
        /// The account, by user name.
        #[arg(long, value_name = "USER")]
        to: String,
    },
    /// Withdraw the offer of a galaxy's space, whoever made it.
    Withdraw {
        #[arg(value_name = "SPACE")]
        space: SpaceName,
    },
    /// List the spaces that are offered to you, with how much comes with
    /// each.
    Offers {
        /// List the offers of this galaxy's spaces instead, to whom each is
        /// made and by whom.
        #[arg(long, value_name = "GALAXY")]
        galaxy: Option<GalaxyName>,
    },
    /// Accept a space that is offered to you. Shows what comes with it and
    /// asks first; names it afterwards.
    Accept {
        #[arg(value_name = "SPACE")]
        space: SpaceName,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
    /// Decline a space that is offered to you.
    Decline {
        #[arg(value_name = "SPACE")]
        space: SpaceName,
    },
}

/// How a space that a galaxy owns gets to another owner.
pub(super) fn out_of_its_galaxy(space: &SpaceName) -> String {
    format!(
        "It comes out of there by an offer to an account, `openseat spaces offer {space} --to \
         <USER>`, and `openseat spaces accept {space}` by that account"
    )
}

/// Asks the question unless `yes`. Without an answer nothing is `done`.
pub(super) fn confirm(question: &str, yes: bool, done: &str) -> Result<()> {
    if yes || output::confirm(question) {
        return Ok(());
    }
    Err(Failure::usage(format!(
        "not confirmed; nothing was {done}. Without a terminal, give --yes"
    )))
}

fn list(points: &[String]) {
    for point in points {
        eprintln!("  * {point}");
    }
}

// ---- when the answer does not say what happened ----

/// Whether the failure leaves open what the Hub did: no answer, one that
/// cannot be read, or an error of the Hub itself.
pub(super) fn unclear(failure: &Failure) -> bool {
    match failure {
        Failure::Unreachable(_) | Failure::Unknown(_) => true,
        Failure::Api(body) => body.code.http_status().is_none_or(|status| status >= 500),
        _ => false,
    }
}

/// What a command that moves a space says when its answer did not tell.
struct Told {
    /// What was asked for: the space was `moved`.
    done: &'static str,
    /// After the space has moved.
    moved: String,
    /// While that is not known: where to look before the next try.
    look: String,
}

/// What `move` and `accept` end with when they failed. The space is read
/// again, since a lost answer and some errors come after the space has
/// moved: whoever reads the failure must not be told to move it again.
fn after_failure(
    client: &Client,
    name: &SpaceName,
    failure: Failure,
    has_moved: impl Fn(&Space) -> bool,
    told: Told,
) -> Failure {
    let refused_as_who_asks = match &failure {
        Failure::Usage(_) | Failure::NotSignedIn(_) => true,
        Failure::Api(body) => body.code.as_str().starts_with("auth."),
        _ => false,
    };
    if refused_as_who_asks {
        return failure;
    }
    let not_known = format!("It is not known whether `{name}` was {}.", told.done);
    let look = format!("{} The Hub may still be at it.", told.look);
    match client.get::<Space>(&space_path(name)) {
        Ok(space) if has_moved(&space) => failure.advised(format!(
            "`{name}` belongs to `{}` now. {}",
            output::clean(&space.owner),
            told.moved
        )),
        Ok(space) if unclear(&failure) => failure.advised(format!(
            "{not_known} A moment later it still belonged to `{}`. {look}",
            output::clean(&space.owner)
        )),
        // An offered space is not open to whom it is offered.
        Err(Failure::Api(body))
            if body.code == ErrorCode::RequestNotFound && !unclear(&failure) =>
        {
            in_its_time(failure)
        }
        Ok(_) => in_its_time(failure),
        Err(_) => failure.advised(format!("{not_known} {look}")),
    }
}

/// A refusal, with a next step that fits a move or a mount: that of the code
/// is about a deployment.
pub(super) fn in_its_time(failure: Failure) -> Failure {
    match &failure {
        Failure::Api(body) if body.code == ErrorCode::DeployInProgress => {
            failure.advised("Wait until that has ended, and run the command again.".to_owned())
        }
        _ => failure,
    }
}

// ---- into a galaxy ----

fn move_in(
    ctx: &Ctx,
    client: &Client,
    name: &SpaceName,
    galaxy: &GalaxyName,
    yes: bool,
) -> Result<()> {
    let space: Space = client.get(&space_path(name))?;
    let owner = output::clean(&space.owner);
    let is_there = |space: &Space| space.galaxy.as_deref() == Some(galaxy.as_str());
    if is_there(&space) {
        return Err(Failure::usage(format!(
            "the space `{name}` is in the galaxy `{galaxy}` already"
        )));
    }
    if space.owner_kind != OwnerKind::User {
        return Err(Failure::usage(format!(
            "the space `{name}` belongs to `{owner}`. {}. Then it can be moved",
            out_of_its_galaxy(name)
        )));
    }
    // A galaxy that is not there needs no answer.
    let _: Galaxy = client.get(&galaxy_path(galaxy))?;
    eprintln!(
        "This moves the space `{name}` at {} into the galaxy `{galaxy}`.",
        output::clean(&space.url)
    );
    eprintln!("What changes:");
    list(&[
        format!(
            "The galaxy `{galaxy}` owns it then, not `{owner}`. Its members hold in the space \
             what their galaxy roles give, also while it is private; its owners may do \
             everything, and delete it."
        ),
        format!(
            "`{owner}` gets the role `collaborator` in it, which counts only while that account \
             is a member of the galaxy."
        ),
        "It comes out of the galaxy only by an offer that somebody there makes.".to_owned(),
        "The owner's approval ends, and viewers who agreed that it uses their accounts at a \
         service are asked again."
            .to_owned(),
        "Its notification is suspended, and its access to its own state is off.".to_owned(),
        "Its instances are replaced, with the variables of the galaxy. The code is not deployed \
         again."
            .to_owned(),
    ]);
    eprintln!("What stays:");
    list(&[
        "Its name and addresses, its versions and settings, its data and its secrets.".to_owned(),
        "Its other access rules, its Git source and its integrations.".to_owned(),
    ]);
    confirm("Move it?", yes, "moved")?;
    let moved: Space = client
        .call(Method::Post, &adopt_path(galaxy, name), &NoFields {}, None)
        .map_err(|failure| {
            let told = Told {
                done: "moved",
                moved: "Do not move it again.".to_owned(),
                look: format!(
                    "Look at its owner with `openseat status --space {name}` before you try again."
                ),
            };
            after_failure(client, name, failure, is_there, told)
        })?;
    ctx.out.emit(&moved, || {
        println!("Moved `{name}` into the galaxy `{galaxy}`.");
    });
    Ok(())
}

// ---- out of a galaxy ----

/// The galaxy that owns the space.
fn galaxy_of(client: &Client, name: &SpaceName) -> Result<GalaxyName> {
    let space: Space = client.get(&space_path(name))?;
    let galaxy = space.galaxy.as_deref().and_then(|g| g.parse().ok());
    galaxy.ok_or_else(|| {
        Failure::usage(format!(
            "the space `{name}` belongs to no galaxy, but to `{}`; only a galaxy's space is \
             offered",
            output::clean(&space.owner)
        ))
    })
}

fn offer(ctx: &Ctx, client: &Client, name: &SpaceName, to: String) -> Result<()> {
    let galaxy = galaxy_of(client, name)?;
    let offer: Offer = client
        .call(
            Method::Put,
            &offer_path(&galaxy, name),
            &PutOffer { to_user: to },
            None,
        )
        .map_err(|failure| match &failure {
            Failure::Api(body) if body.code == ErrorCode::ConflictRevision => failure.advised(
                format!("`openseat spaces withdraw {name}` ends the offer that there is."),
            ),
            _ if unclear(&failure) => failure.advised(format!(
                "It is not known whether the offer was made. `openseat spaces withdraw {name}` \
                 ends it if it was, and answers `offer.not_found` if there is none."
            )),
            _ => failure,
        })?;
    ctx.out.emit(&offer, || {
        println!(
            "Offered `{name}` to `{}` until {}. That account accepts it with `openseat spaces \
             accept {name}`; `openseat spaces withdraw {name}` ends the offer.",
            output::clean(&offer.to_user),
            offer.expires_at
        );
    });
    Ok(())
}

fn withdraw(ctx: &Ctx, client: &Client, name: &SpaceName) -> Result<()> {
    let galaxy = galaxy_of(client, name)?;
    let path = offer_path(&galaxy, name);
    client.send(Method::Delete, &path, Payload::Empty, None, Auth::Token)?;
    ctx.out.emit(&serde_json::json!({ "withdrawn": name }), || {
        println!("The offer of `{name}` is withdrawn.");
    });
    Ok(())
}

fn yes_or_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "-",
    }
}

/// The offers that the galaxy made.
fn offers_of(ctx: &Ctx, client: &Client, galaxy: &GalaxyName) -> Result<()> {
    let offers: Vec<Offer> = client.get(&space_offers_path(galaxy))?;
    ctx.out.emit(&offers, || {
        let rows: Vec<_> = offers
            .iter()
            .map(|o| {
                vec![
                    o.space.to_string(),
                    o.to_user.clone(),
                    o.by_user.clone(),
                    o.expires_at.to_string(),
                ]
            })
            .collect();
        table(&["SPACE", "TO", "BY", "UNTIL"], &rows);
    });
    Ok(())
}

fn offers(ctx: &Ctx, client: &Client) -> Result<()> {
    let offers: Vec<Offer> = client.get(galaxies::OFFERS.path)?;
    ctx.out.emit(&offers, || {
        let rows: Vec<_> = offers
            .iter()
            .map(|o| {
                vec![
                    o.space.to_string(),
                    o.galaxy.to_string(),
                    o.by_user.clone(),
                    o.expires_at.to_string(),
                    opt(o.secret_count.as_ref()),
                    opt(o.attachment_count.as_ref()),
                    opt(o.rule_count.as_ref()),
                    yes_or_no(o.has_source).to_owned(),
                ]
            })
            .collect();
        table(
            &[
                "SPACE",
                "GALAXY",
                "BY",
                "UNTIL",
                "SECRETS",
                "INTEGRATIONS",
                "RULES",
                "GIT SOURCE",
            ],
            &rows,
        );
    });
    Ok(())
}

/// How much comes with an offered space, in words.
fn comes_with(offer: &Offer) -> String {
    let count = |n: Option<u64>, one: &str, several: &str| match n {
        Some(1) => format!("1 {one}"),
        Some(n) => format!("{n} {several}"),
        None => format!("an unknown number of {several}"),
    };
    format!(
        "{}, {}, {} and {}",
        count(offer.secret_count, "secret", "secrets"),
        count(offer.attachment_count, "integration", "integrations"),
        count(offer.rule_count, "access rule", "access rules"),
        match offer.has_source {
            Some(true) => "a Git source",
            Some(false) => "no Git source",
            None => "perhaps a Git source",
        }
    )
}

/// Where the parts of a space that came with it are looked at.
fn look_through(name: &SpaceName) -> String {
    format!(
        "Look at what came with it: `openseat secrets list --space {name}`, `openseat \
         integrations attached {name}`, `openseat source show --space {name}` and `openseat \
         access show --space {name}`."
    )
}

fn source_text(source: &Source) -> String {
    let mut text = format!(
        "`{}` at `{}`, path `{}`, of `{}`",
        output::clean(&source.repository),
        output::clean(&source.git_ref),
        output::clean(&source.path),
        output::clean(&source.integration)
    );
    if source.follow {
        text.push_str(&format!(
            ", followed with the account of `{}`",
            output::clean(&source.set_by)
        ));
    }
    text
}

/// What stayed with the space. A part that the Hub left out is not told as
/// one that is empty.
fn print_stays(stays: &Stays) {
    const NOT_SHOWN: &str = "not shown: this token may not read them, or the Hub could not";
    let line = |names: Option<Vec<String>>| match names {
        None => NOT_SHOWN.to_owned(),
        Some(names) if names.is_empty() => "none".to_owned(),
        Some(names) => names.join(", "),
    };
    let secrets = stays.secrets.as_ref();
    println!(
        "secrets:      {}",
        line(secrets.map(|s| s.iter().map(|name| output::clean(name)).collect()))
    );
    let attached = stays.attachments.as_ref().map(|list| {
        list.iter()
            .map(|a| {
                format!(
                    "{} ({}), attached by `{}`",
                    output::clean(&a.integration),
                    word(&a.attached_as),
                    output::clean(&a.attached_by)
                )
            })
            .collect()
    });
    println!("integrations: {}", line(attached));
    println!(
        "Git source:   {}",
        match (&stays.source, stays.has_source) {
            (Some(source), _) => source_text(source),
            (None, Some(false)) => "none".to_owned(),
            (None, Some(true)) => "there is one; it could not be read".to_owned(),
            (None, None) => NOT_SHOWN.to_owned(),
        }
    );
    match &stays.rules {
        None => println!("access rules: {NOT_SHOWN}"),
        Some(rules) if rules.is_empty() => println!("access rules: none"),
        Some(rules) => {
            println!("access rules:");
            print_rules(rules);
        }
    }
}

fn no_offer(name: &SpaceName) -> Failure {
    Failure::from(Error::new(
        ErrorCode::OfferNotFound,
        "There is no offer of this space to you.",
    ))
    .advised(format!(
        "`openseat spaces offers` lists the offers to you. If you accepted this one before, \
         `openseat status --space {name}` shows you as the owner."
    ))
}

fn accept(ctx: &Ctx, client: &Client, name: &SpaceName, yes: bool) -> Result<()> {
    let offers: Vec<Offer> = client.get(galaxies::OFFERS.path)?;
    let offer = offers.into_iter().find(|o| o.space == *name);
    let offer = offer.ok_or_else(|| no_offer(name))?;
    eprintln!(
        "`{}` offers you the space `{name}` of the galaxy `{}`, until {}.",
        output::clean(&offer.by_user),
        offer.galaxy,
        offer.expires_at
    );
    eprintln!(
        "With it come {}. They are named when you have accepted.",
        comes_with(&offer)
    );
    eprintln!("What changes:");
    list(&[
        "You own it then, and you decide who opens and changes it.".to_owned(),
        "What the members of the galaxy may do there by their galaxy roles ends, and so do the \
         rules that count only for members. The rules counted above stay: whom they name goes on \
         using the space."
            .to_owned(),
        "Its mounts of the galaxy's volumes end; what is in the volumes stays in the galaxy."
            .to_owned(),
        "Viewers who agreed that it uses their accounts at a service are asked again.".to_owned(),
        "Its notification is suspended, and its access to its own state is off.".to_owned(),
        "Its instances are replaced, without the variables of the galaxy. The code is not \
         deployed again."
            .to_owned(),
    ]);
    eprintln!("What stays:");
    list(&["Its name and addresses, its versions and settings, and its own data.".to_owned()]);
    confirm("Accept it?", yes, "accepted")?;
    let is_mine =
        |space: &Space| space.owner_kind == OwnerKind::User && space.owner == offer.to_user;
    let accepted: Accepted = client
        .call(Method::Post, &accept_path(name), &NoFields {}, None)
        .map_err(|failure| {
            let told = Told {
                done: "accepted",
                moved: format!("Do not accept it again. {}", look_through(name)),
                look: format!(
                    "When it is yours, `openseat status --space {name}` shows you as its owner; \
                     look there before you try again."
                ),
            };
            after_failure(client, name, failure, is_mine, told)
        })?;
    ctx.out.emit(&accepted, || {
        println!("You own `{name}` now.");
        match &accepted.space {
            Some(space) => println!("{}", output::clean(&space.url)),
            None => println!(
                "It could not be read after that; `openseat status --space {name}` shows it."
            ),
        }
        println!("What came with it:");
        print_stays(&accepted.stays);
    });
    Ok(())
}

fn decline(ctx: &Ctx, client: &Client, name: &SpaceName) -> Result<()> {
    client.send(
        Method::Post,
        &decline_path(name),
        Payload::json(&NoFields {})?,
        None,
        Auth::Token,
    )?;
    ctx.out.emit(&serde_json::json!({ "declined": name }), || {
        println!("Declined the offer of `{name}`.");
    });
    Ok(())
}

pub fn run(ctx: &Ctx, args: SpacesArgs) -> Result<()> {
    let client = ctx.client()?;
    client.require_galaxies()?;
    let done = match args.command {
        SpacesCommand::Move {
            space,
            to_galaxy,
            yes,
        } => move_in(ctx, &client, &space, &to_galaxy, yes),
        SpacesCommand::Offer { space, to } => offer(ctx, &client, &space, to),
        SpacesCommand::Withdraw { space } => withdraw(ctx, &client, &space),
        SpacesCommand::Offers { galaxy: None } => offers(ctx, &client),
        SpacesCommand::Offers {
            galaxy: Some(galaxy),
        } => offers_of(ctx, &client, &galaxy),
        SpacesCommand::Accept { space, yes } => accept(ctx, &client, &space, yes),
        SpacesCommand::Decline { space } => decline(ctx, &client, &space),
    };
    done.map_err(|failure| explain(&client, failure))
}
