//! `openseat notify`: show, set, rotate, test and clear the notification of
//! a space (webhooks, §4). The signing secret is printed once, when it is
//! made, and written nowhere else.

use super::{Ctx, space_name};
use crate::client::{Auth, Payload};
use crate::output::{self, Failure, Result};
use openseat_types::ErrorCode;
use openseat_types::api::Method;
use openseat_types::api::hooks::{
    NOTIFY_DELETE, NOTIFY_GET, NOTIFY_PUT, NOTIFY_ROTATE, NOTIFY_TEST, NotifyOn, NotifySettings,
    SetNotify,
};
use openseat_types::id::SpaceName;

#[derive(clap::Args)]
pub struct NotifyArgs {
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(short, long, value_name = "NAME")]
    space: Option<String>,
    /// The address to call. It must be `https`, and the Hub must be allowed
    /// to reach it. A new address makes a new signing secret, shown once.
    #[arg(long, value_name = "URL", conflicts_with_all = ["rotate_secret", "test", "clear"])]
    url: Option<String>,
    /// When to call: `failure` (the default) or `always`.
    #[arg(long, value_name = "failure|always", value_parser = parse_on, conflicts_with_all = ["rotate_secret", "test", "clear"])]
    on: Option<NotifyOn>,
    /// Make a new signing secret and show it once.
    #[arg(long, conflicts_with_all = ["test", "clear"])]
    rotate_secret: bool,
    /// Send one delivery of the kind `test` to the address.
    #[arg(long, conflicts_with = "clear")]
    test: bool,
    /// Remove the notification and what waits to be sent.
    #[arg(long)]
    clear: bool,
}

fn parse_on(text: &str) -> std::result::Result<NotifyOn, String> {
    NotifyOn::ALL
        .into_iter()
        .find(|on| on.as_str() == text)
        .ok_or_else(|| "`failure` or `always`".to_owned())
}

fn path(route: &openseat_types::api::Route, space: &SpaceName) -> Result<String> {
    route
        .fill(&[space.as_str()])
        .ok_or_else(|| Failure::usage("the space name cannot be used in an address"))
}

pub fn notify(ctx: &Ctx, args: NotifyArgs) -> Result<()> {
    let space = space_name(args.space.as_deref())?;
    let client = ctx.client()?;
    let here = path(&NOTIFY_GET, &space)?;
    if args.clear {
        client.send(
            Method::Delete,
            &path(&NOTIFY_DELETE, &space)?,
            Payload::Empty,
            None,
            Auth::Token,
        )?;
        ctx.out
            .emit(&serde_json::json!({ "cleared": space.as_str() }), || {
                println!("Space `{space}` has no notification now, and nothing waits to be sent.");
            });
        return Ok(());
    }
    if args.test {
        client.send(
            Method::Post,
            &path(&NOTIFY_TEST, &space)?,
            Payload::Empty,
            None,
            Auth::Token,
        )?;
        ctx.out.emit(&serde_json::json!({ "queued": true }), || {
            println!(
                "One delivery of the kind `test` is queued. `openseat notify` shows its \
                     outcome within a minute."
            );
        });
        return Ok(());
    }
    if args.rotate_secret {
        let shown: NotifySettings =
            client.call_empty(Method::Post, &path(&NOTIFY_ROTATE, &space)?)?;
        print_settings(ctx, &space, &shown);
        return Ok(());
    }
    if let Some(url) = args.url {
        // The revision read goes with the change; none is set yet: `0`.
        // Without `--on`, a row that exists keeps the `on` it has.
        let (revision, current_on) = match client.get::<NotifySettings>(&here) {
            Ok(current) => (current.revision, Some(current.on)),
            Err(Failure::Api(e)) if e.code == ErrorCode::NotifyNotSet => (0, None),
            Err(e) => return Err(e),
        };
        let body = SetNotify {
            url,
            on: args.on.or(current_on).unwrap_or(NotifyOn::Failure),
        };
        let shown: NotifySettings = client.call(
            Method::Put,
            &path(&NOTIFY_PUT, &space)?,
            &body,
            Some(revision),
        )?;
        print_settings(ctx, &space, &shown);
        return Ok(());
    }
    if let Some(on) = args.on {
        // Only `on` changes: the address is the stored one, which the Hub
        // does not show, so a change of `on` names the address again.
        return Err(Failure::usage(format!(
            "`--on {}` goes with `--url <address>`: the Hub does not show the address, so it is \
             given again to change when the call is made",
            on.as_str()
        )));
    }
    let shown: NotifySettings = client.get(&here)?;
    print_settings(ctx, &space, &shown);
    Ok(())
}

fn print_settings(ctx: &Ctx, space: &SpaceName, shown: &NotifySettings) {
    ctx.out.emit(shown, || {
        println!("space:        {space}");
        println!("host:         {}", output::clean(&shown.host));
        println!("on:           {}", shown.on.as_str());
        if let Some(by) = &shown.set_by {
            println!("set by:       {}", output::clean(by));
        }
        if let Some(why) = shown.suspended {
            println!(
                "suspended:    {} (set an address again with `--url`, which makes a new secret, \
                 or clear it)",
                why.as_str()
            );
        }
        match (&shown.last_outcome, &shown.last_outcome_at) {
            (Some(outcome), Some(at)) => {
                println!("last outcome: {} at {at}", output::clean(outcome));
            }
            _ => println!("last outcome: none yet"),
        }
        println!("given up:     {}", shown.given_up);
        println!("dropped:      {}", shown.dropped);
        if let Some(secret) = &shown.secret {
            println!();
            println!("signing secret (shown once, keep it with the receiver):");
            println!("  {secret}");
        }
    });
}
