//! `openseat schedule`: show, set, clear, pause and resume the schedule
//! of a script or a document between deployments.

use super::{Ctx, space_name};
use crate::client::{Auth, Client, Payload};
use crate::output::{self, Failure, Result, word};
use openseat_types::api::Method;
use openseat_types::api::schedules::{
    Schedule, ScheduleQuery, SetSchedule, pause_path, resume_path, schedule_path,
};
use openseat_types::id::SpaceName;
use openseat_types::schedule::Missed;

/// The line that says where a schedule lasts.
const LASTING: &str = "The next deployment takes the schedule from the project file: \
                       set it in the [job] table of openseat.toml to keep it.";

#[derive(clap::Args)]
pub struct ScheduleArgs {
    /// Five cron fields, such as "0 7 * * 1-5". Without them, and without
    /// --clear, --pause or --resume, the schedule is shown.
    #[arg(value_name = "FIELDS", conflicts_with_all = ["clear", "pause", "resume"])]
    fields: Option<String>,
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(short, long, value_name = "NAME")]
    space: Option<String>,
    /// The IANA zone the fields are read in, such as Europe/Warsaw. UTC
    /// when not given.
    #[arg(long, value_name = "ZONE", requires = "fields")]
    timezone: Option<String>,
    /// What to do about firings the Hub missed: `skip` (the default) or
    /// `run_once`.
    #[arg(long, value_name = "skip|run_once", value_parser = parse_missed, requires = "fields")]
    missed: Option<Missed>,
    /// Remove the schedule.
    #[arg(long, conflicts_with_all = ["pause", "resume"])]
    clear: bool,
    /// Stop firing until --resume. Firings while paused are not made up.
    #[arg(long, conflicts_with = "resume")]
    pause: bool,
    /// Fire again from the next firing time.
    #[arg(long)]
    resume: bool,
    /// A variant's own schedule: shown, paused or resumed. It is set in
    /// `[variants.<name>]` of openseat.toml only.
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["fields", "clear"],
        value_parser = super::variants::parse_variant
    )]
    variant: Option<String>,
}

fn parse_missed(text: &str) -> std::result::Result<Missed, String> {
    Missed::parse(text).ok_or_else(|| "expected `skip` or `run_once`".to_owned())
}

fn older_hub(client: &Client, e: Failure) -> Failure {
    super::integrations::older_hub_for(client, e, "schedules")
}

pub fn schedule(ctx: &Ctx, args: ScheduleArgs) -> Result<()> {
    let space = space_name(args.space.as_deref())?;
    let client = ctx.client()?;
    if args.variant.is_some() {
        super::variants::hub_knows_variants(&client, &space)?;
    }
    let query = ScheduleQuery {
        variant: args.variant.clone(),
    }
    .to_query();
    if args.clear {
        client
            .send(
                Method::Delete,
                &schedule_path(&space),
                Payload::Empty,
                None,
                Auth::Token,
            )
            .map_err(|e| older_hub(&client, e))?;
        ctx.out
            .emit(&serde_json::json!({ "cleared": space.as_str() }), || {
                println!("Space `{space}` has no schedule now.");
                println!("{LASTING}");
            });
        return Ok(());
    }
    let (shown, changed): (Schedule, bool) = if let Some(fields) = args.fields {
        let body = SetSchedule {
            schedule: fields,
            timezone: args.timezone,
            missed: args.missed,
        };
        let shown = client
            .call(Method::Put, &schedule_path(&space), &body, None)
            .map_err(|e| older_hub(&client, e))?;
        (shown, true)
    } else if args.pause || args.resume {
        let path = if args.pause {
            pause_path(&space)
        } else {
            resume_path(&space)
        };
        let shown = client
            .call_empty(Method::Post, &format!("{path}{query}"))
            .map_err(|e| older_hub(&client, e))?;
        (shown, false)
    } else {
        let shown = client
            .get(&format!("{}{query}", schedule_path(&space)))
            .map_err(|e| older_hub(&client, e))?;
        (shown, false)
    };
    ctx.out.emit(&shown, || {
        if let Some(variant) = &args.variant {
            println!("variant:  {}", output::clean(variant));
        }
        print_schedule(&space, &shown);
        if changed {
            println!("\n{LASTING}");
        }
    });
    Ok(())
}

pub fn print_schedule(space: &SpaceName, shown: &Schedule) {
    println!("space:    {space}");
    println!("schedule: {}", output::clean(&shown.schedule));
    println!("timezone: {}", output::clean(&shown.timezone));
    println!("missed:   {}", shown.missed.as_str());
    println!("state:    {}", state_text(shown));
    match &shown.last {
        Some(last) => println!(
            "last:     {} (run {})",
            output::clean(&last.scheduled_for),
            last.run_id
        ),
        None => println!("last:     none"),
    }
    if shown.next.is_empty() {
        println!("next:     none");
    }
    for (i, at) in shown.next.iter().enumerate() {
        let label = if i == 0 { "next:" } else { "" };
        println!("{label:<10}{}", output::clean(at));
    }
}

fn state_text(shown: &Schedule) -> String {
    use openseat_types::api::schedules::ScheduleState;
    match shown.state {
        ScheduleState::Active => "active".to_owned(),
        ScheduleState::Paused => "paused; resume it with `openseat schedule --resume`".to_owned(),
        ScheduleState::Waiting => {
            format!(
                "{}; the space has no active version, so firings start nothing",
                word(&shown.state)
            )
        }
    }
}

/// The space's schedule, or `None` when it has none or the Hub does not
/// know schedules. For commands that show it beside something else.
pub fn schedule_if_any(client: &Client, space: &SpaceName) -> Option<Schedule> {
    client.get(&schedule_path(space)).ok()
}

/// A line when a command changed the space's schedule, comparing what
/// [`schedule_if_any`] read before and after.
pub fn changed_line(
    space: &SpaceName,
    before: Option<&Schedule>,
    after: Option<&Schedule>,
) -> Option<String> {
    let key = |s: &Schedule| (s.schedule.clone(), s.timezone.clone(), s.missed);
    match (before, after) {
        (Some(b), Some(a)) if key(b) == key(a) => None,
        (None, None) => None,
        (Some(b), None) => Some(format!(
            "This removed the schedule of space `{space}` ({} in {}).",
            output::clean(&b.schedule),
            output::clean(&b.timezone)
        )),
        (None, Some(a)) => Some(format!(
            "Space `{space}` now has the schedule {} in {}.",
            output::clean(&a.schedule),
            output::clean(&a.timezone)
        )),
        (Some(b), Some(a)) => Some(format!(
            "This changed the schedule of space `{space}` from {} in {} ({}) to {} in {} ({}).",
            output::clean(&b.schedule),
            output::clean(&b.timezone),
            b.missed.as_str(),
            output::clean(&a.schedule),
            output::clean(&a.timezone),
            a.missed.as_str()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::api::schedules::ScheduleState;

    fn shown(fields: &str, zone: &str) -> Schedule {
        Schedule {
            schedule: fields.into(),
            timezone: zone.into(),
            missed: Missed::Skip,
            state: ScheduleState::Active,
            next: vec![],
            last: None,
        }
    }

    #[test]
    fn a_change_of_the_schedule_is_named() {
        let space: SpaceName = "nightly".parse().unwrap();
        let a = shown("0 7 * * *", "UTC");
        let b = shown("0 8 * * *", "UTC");
        assert_eq!(changed_line(&space, Some(&a), Some(&a)), None);
        assert_eq!(changed_line(&space, None, None), None);
        assert!(
            changed_line(&space, Some(&a), None)
                .unwrap()
                .contains("removed")
        );
        assert!(
            changed_line(&space, None, Some(&a))
                .unwrap()
                .contains("now has")
        );
        let line = changed_line(&space, Some(&a), Some(&b)).unwrap();
        assert!(
            line.contains("0 7 * * *") && line.contains("0 8 * * *"),
            "{line}"
        );
    }
}
