//! `openseat run` and `openseat runs`: start a run of a script or a
//! document, follow it, and look at the runs and outputs of a space.

use super::{Ctx, space_name};
use crate::answers::{Run, RunEnd, RunEvent, state_word, trigger_text};
use crate::client::Client;
use crate::output::{self, Failure, Result, opt, table};
use openseat_types::api::deployments::DeploymentLogQuery;
use openseat_types::api::roles::Answered;
use openseat_types::api::runs::{
    CreateRun, Output, OutputsQuery, RunState, cancel_path, cli_exit_code, log_path, outputs_path,
    run_path, runs_path,
};
use openseat_types::api::{Method, Page, PageQuery};
use openseat_types::id::{RunId, SpaceName};
use serde_json::{Map, Value as Json};
use std::time::Duration;

/// Reconnections in a row that may fail before following is given up.
const MAX_FAILED_CONNECTS: u32 = 8;

/// How often `--wait` asks how the run is doing.
const WAIT_POLL: Duration = Duration::from_secs(1);

#[derive(clap::Args)]
pub struct RunArgs {
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(value_name = "SPACE")]
    space: Option<String>,
    /// Print what the run writes, and exit with its exit code.
    #[arg(short, long)]
    follow: bool,
    /// Wait quietly until the run has ended, and exit with its exit code.
    #[arg(long, conflicts_with = "follow")]
    wait: bool,
    /// A value for one of the space's parameters, as NAME=VALUE; repeat for
    /// more. The others take their defaults. Values are stored with the run
    /// and visible to the space's collaborators. Never pass a secret.
    #[arg(long = "param", value_name = "NAME=VALUE")]
    params: Vec<String>,
    /// Render one of the space's variants, with the values its
    /// `[variants.<name>]` gives; `openseat variants` lists them.
    #[arg(long, value_name = "NAME", conflicts_with = "params", value_parser = super::variants::parse_variant)]
    variant: Option<String>,
}

/// The values of `--param`: the first `=` separates the name from the
/// value, which is sent as text for the Hub to convert. A message never
/// repeats a value.
pub fn given_values(args: &[String]) -> Result<Option<Map<String, Json>>> {
    if args.is_empty() {
        return Ok(None);
    }
    let mut values = Map::new();
    for arg in args {
        let Some((name, value)) = arg.split_once('=') else {
            return Err(Failure::usage(
                "`--param` takes NAME=VALUE, with `=` between the name and the value",
            ));
        };
        if name.is_empty() {
            return Err(Failure::usage("`--param` needs a name before `=`"));
        }
        if values
            .insert(name.to_owned(), Json::String(value.to_owned()))
            .is_some()
        {
            return Err(Failure::usage(format!(
                "`--param {}` is given twice",
                output::clean(name)
            )));
        }
    }
    Ok(Some(values))
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct RunsArgs {
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(value_name = "SPACE")]
    space: Option<String>,
    /// At most this many, newest first (default 20).
    #[arg(short = 'n', long)]
    limit: Option<u32>,
    #[command(subcommand)]
    command: Option<RunsCommand>,
}

#[derive(clap::Subcommand)]
pub enum RunsCommand {
    /// Show one run.
    Show {
        #[arg(value_name = "ID")]
        id: RunId,
    },
    /// Cancel a run that waits or is going.
    Cancel {
        #[arg(value_name = "ID")]
        id: RunId,
    },
    /// Print what a run wrote.
    Log {
        #[arg(value_name = "ID")]
        id: RunId,
        /// Keep printing until the run has ended, and exit with its exit code.
        #[arg(short, long)]
        follow: bool,
    },
    /// List the outputs a space keeps, and which one it serves.
    Outputs {
        /// The space; by default the one of openseat.toml in this directory.
        #[arg(value_name = "SPACE")]
        space: Option<String>,
        /// Only the outputs of this variant.
        #[arg(long, value_name = "NAME", value_parser = super::variants::parse_variant)]
        variant: Option<String>,
    },
}

/// How a run that is over ended, as a failure of the command when it did
/// not succeed. The command's exit code is the run's.
fn ended(run_id: RunId, result: &RunEnd) -> Result<()> {
    if result.state == Answered::Known(RunState::Succeeded) {
        return Ok(());
    }
    // An end of a later release is no success this program knows.
    let state = result.state.known().unwrap_or(RunState::Failed);
    let code = cli_exit_code(state, result.exit_code);
    let mut message = format!("run {run_id} {}", state_text(&result.state));
    if let Some(reason) = &result.reason {
        message.push_str(&format!(" ({})", output::clean(reason)));
    }
    if let Some(text) = &result.message {
        message.push_str(&format!(": {}", output::clean(text)));
    }
    Err(Failure::RunEnded {
        // A process exit code is one byte.
        code: u8::try_from(code).unwrap_or(1).max(1),
        message,
    })
}

fn state_text(state: &Answered<RunState>) -> String {
    let Answered::Known(known) = state else {
        return format!("ended as `{}`", state_word(state));
    };
    match known {
        RunState::Queued => "is queued",
        RunState::Running => "is running",
        RunState::Succeeded => "succeeded",
        RunState::Failed => "failed",
        RunState::TimedOut => "took too long and was ended",
        RunState::Cancelled => "was cancelled",
        RunState::Lost => "was lost",
    }
    .to_owned()
}

fn result_of(run: &Run) -> RunEnd {
    RunEnd {
        state: run.state.clone(),
        reason: run.reason.clone(),
        exit_code: run.exit_code,
        message: run.message.clone(),
    }
}

/// Follows a run's log to its `result` event, printing each line once.
/// The server resumes after the id of the last line it sent, so a broken
/// connection loses nothing and repeats nothing.
fn follow_log(client: &Client, id: RunId, json: bool) -> Result<RunEnd> {
    let path = format!(
        "{}{}",
        log_path(id),
        DeploymentLogQuery { follow: Some(true) }.to_query()
    );
    let mut last_id: Option<String> = None;
    let mut failed_connects = 0;
    loop {
        match client.stream(&path, last_id.as_deref()) {
            Ok(mut stream) => {
                failed_connects = 0;
                while let Ok(Some(frame)) = stream.next_frame() {
                    let Some(event) = RunEvent::from_frame(&frame) else {
                        // An event type of a later release: skipped.
                        continue;
                    };
                    match event {
                        RunEvent::Result(result) => return Ok(result),
                        RunEvent::Line { text, sent } => {
                            if frame.id.is_some() {
                                last_id = frame.id.clone();
                            }
                            if json {
                                println!("{}", sent);
                            } else {
                                println!("{}", output::clean(&text));
                            }
                        }
                    }
                }
            }
            Err(failure @ Failure::Unreachable(_)) => {
                failed_connects += 1;
                if failed_connects > MAX_FAILED_CONNECTS {
                    return Err(failure);
                }
            }
            Err(other) => return Err(other),
        }
        // The stream ended without a result: the Hub restarted, or the
        // connection broke. The record says whether the run is over.
        let pause = Duration::from_millis(200 * (1 << failed_connects.min(5)));
        std::thread::sleep(pause.min(Duration::from_secs(5)));
        match client.get::<Run>(&run_path(id)) {
            Ok(_) => {}
            Err(failure @ Failure::Unreachable(_)) => {
                failed_connects += 1;
                if failed_connects > MAX_FAILED_CONNECTS {
                    return Err(failure);
                }
            }
            Err(other) => return Err(other),
        }
    }
}

fn continue_hint(id: RunId) -> String {
    format!(
        "Run {id} continues on the server. Follow it with `openseat runs log {id} --follow`, \
         or end it with `openseat runs cancel {id}`."
    )
}

/// Ctrl-C ends the CLI, not the run.
fn keep_running_on_interrupt(id: RunId) {
    let hint = continue_hint(id);
    let _ = ctrlc::set_handler(move || {
        eprintln!("\nStopped following. {hint}");
        std::process::exit(130);
    });
}

/// The run of an answer. The error quotes the answer, so it is cleaned.
fn read_run(answer: Json) -> Result<Run> {
    serde_json::from_value(answer).map_err(|e| {
        let e = output::clean(&e.to_string());
        Failure::unreachable(format!("The server's answer is not a run: {e}."))
    })
}

/// The run a request with values started. A Hub older than parameters
/// ignores the values and answers without `params`: the run it started
/// uses the defaults, so the command fails and names the run, which the
/// user may cancel (M2 of the review of 3d.1-B).
fn taken_values(answer: Json) -> Result<Run> {
    let has_params = answer.get("params").is_some();
    let run = read_run(answer)?;
    if !has_params {
        return Err(Failure::unreachable(format!(
            "The Hub is older than parameters and did not take the values given with \
             `--param`: run {id} of `{space}` uses the space's defaults. Cancel it with \
             `openseat runs cancel {id}` if those are not wanted.",
            id = run.id,
            space = run.space,
        )));
    }
    Ok(run)
}

/// The run a request for a variant started. A Hub older than variants
/// does not render the variant: the command fails and names the run it
/// started instead, which the user may cancel.
fn of_variant(answer: Json, variant: &str) -> Result<Run> {
    let run = read_run(answer)?;
    if run.variant.as_deref() != Some(variant) {
        return Err(Failure::unreachable(format!(
            "The Hub is older than variants and did not take `--variant`: run {id} of \
             `{space}` renders the default. Cancel it with `openseat runs cancel {id}` if it is \
             not wanted.",
            id = run.id,
            space = run.space,
        )));
    }
    Ok(run)
}

pub fn run(ctx: &Ctx, args: RunArgs) -> Result<()> {
    let name = space_name(args.space.as_deref())?;
    let params = given_values(&args.params)?;
    let client = ctx.client()?;
    // Without values or a variant the request has no body, as before
    // parameters, so an earlier Hub still takes it.
    let run: Run = match (params, args.variant) {
        (_, Some(variant)) => {
            // An older Hub would ignore `variant` and render, publish and
            // mail the default: ask first whether it knows variants. The
            // answer is checked as well, in case it does not.
            super::variants::hub_knows_variants(&client, &name)?;
            let answer: Json = client.call(
                Method::Post,
                &runs_path(&name),
                &CreateRun {
                    params: None,
                    variant: Some(variant.clone()),
                },
                None,
            )?;
            of_variant(answer, &variant)?
        }
        (None, None) => client.call_empty(Method::Post, &runs_path(&name))?,
        (Some(params), None) => {
            let answer: Json = client.call(
                Method::Post,
                &runs_path(&name),
                &CreateRun {
                    params: Some(params),
                    variant: None,
                },
                None,
            )?;
            taken_values(answer)?
        }
    };
    if !args.follow && !args.wait {
        ctx.out.emit(&run, || {
            let of = match &run.variant {
                Some(variant) => format!("variant `{}` of `{}`", output::clean(variant), run.space),
                None => format!("`{}`", run.space),
            };
            println!(
                "Run {} of {of} is {}. Follow it with `openseat runs log {} --follow`.",
                run.id,
                state_word(&run.state),
                run.id
            );
        });
        return Ok(());
    }
    keep_running_on_interrupt(run.id);
    if args.follow {
        eprintln!("Run {} of `{}`:", run.id, run.space);
        let result = follow_log(&client, run.id, ctx.out.json).inspect_err(|_| {
            eprintln!("{}", continue_hint(run.id));
        })?;
        return finish(ctx, &client, run.id, &result);
    }
    let mut failed = 0;
    loop {
        std::thread::sleep(WAIT_POLL);
        match client.get::<Run>(&run_path(run.id)) {
            Ok(now) if now.is_over() => {
                return finish(ctx, &client, now.id, &result_of(&now));
            }
            Ok(_) => failed = 0,
            // A Hub that restarts does not end the run: ask again.
            Err(failure @ Failure::Unreachable(_)) => {
                failed += 1;
                if failed > MAX_FAILED_CONNECTS * 4 {
                    eprintln!("{}", continue_hint(run.id));
                    return Err(failure);
                }
            }
            Err(other) => return Err(other),
        }
    }
}

/// Reports a run that has ended: its record with `--json`, a sentence
/// otherwise, and the run's exit code as the command's.
fn finish(ctx: &Ctx, client: &Client, id: RunId, result: &RunEnd) -> Result<()> {
    let record = client.get::<Run>(&run_path(id)).ok();
    if ctx.out.json
        && let Some(record) = &record
    {
        output::print_json(record);
    }
    ended(id, result)?;
    if !ctx.out.json {
        match record {
            Some(run) if run.output_id.is_some() => match &run.message {
                // It succeeded and nobody sees its output: say why.
                Some(note) => eprintln!("Run {id} succeeded. Note: {}.", output::clean(note)),
                None => eprintln!("Run {id} succeeded; its output is published."),
            },
            _ => eprintln!("Run {id} succeeded."),
        }
    }
    Ok(())
}

fn print_run(run: &Run) {
    println!("run:       {}", run.id);
    println!("space:     {}", run.space);
    println!("state:     {}", state_word(&run.state));
    println!("version:   {}", opt(run.version.as_ref()));
    println!("trigger:   {}", trigger_text(run.trigger));
    if let Some(variant) = &run.variant {
        println!("variant:   {}", output::clean(variant));
    }
    if let Some(at) = &run.scheduled_for {
        println!("firing:    {at}");
    }
    println!("attempt:   {}", run.attempt);
    if let Some(of) = run.retry_of {
        println!("retry of:  {of}");
    }
    if let Some(user) = &run.requested_by {
        println!("asked by:  {}", output::clean(user));
    }
    if let Some(values) = &run.params {
        for (name, value) in values {
            let shown = match value {
                Json::String(text) => text.clone(),
                other => other.to_string(),
            };
            println!(
                "param:     {}={}",
                output::clean(name),
                output::clean(&shown)
            );
        }
    }
    println!("exit code: {}", opt(run.exit_code.as_ref()));
    if let Some(reason) = &run.reason {
        println!("reason:    {}", output::clean(reason));
    }
    if let Some(message) = &run.message {
        println!("message:   {}", output::clean(message));
    }
    println!(
        "output:    {}",
        if run.output_id.is_some() {
            "kept"
        } else {
            "none"
        }
    );
    println!("created:   {}", run.created_at);
    println!("started:   {}", opt(run.started_at.as_ref()));
    println!("finished:  {}", opt(run.finished_at.as_ref()));
}

fn list(ctx: &Ctx, name: &SpaceName, limit: Option<u32>) -> Result<()> {
    let client = ctx.client()?;
    let page: Page<Run> = client.get(&format!(
        "{}{}",
        runs_path(name),
        PageQuery {
            limit: Some(limit.unwrap_or(20)),
            after: None
        }
        .to_query()
    ))?;
    ctx.out.emit(&page, || {
        if page.items.is_empty() {
            println!("No runs. Start one with `openseat run {name}`.");
            return;
        }
        let rows: Vec<_> = page
            .items
            .iter()
            .map(|run| {
                vec![
                    run.id.to_string(),
                    state_word(&run.state),
                    opt(run.version.as_ref()),
                    trigger_text(run.trigger).to_owned(),
                    variant_shown(run.variant.as_deref()),
                    run.attempt.to_string(),
                    opt(run.exit_code.as_ref()),
                    run.reason.clone().unwrap_or_default(),
                    run.created_at.to_string(),
                ]
            })
            .collect();
        table(
            &[
                "RUN", "STATE", "VERSION", "TRIGGER", "VARIANT", "ATTEMPT", "EXIT", "REASON",
                "CREATED",
            ],
            &rows,
        );
        if page.next.is_some() {
            println!("Older runs exist; raise `--limit` to see more.");
        }
    });
    Ok(())
}

/// A variant in a table: `-` for the default rendering.
fn variant_shown(variant: Option<&str>) -> String {
    variant.map_or_else(|| "-".to_owned(), output::clean)
}

fn outputs(ctx: &Ctx, name: &SpaceName, variant: Option<String>) -> Result<()> {
    let client = ctx.client()?;
    let page: Page<Output> = client.list_all(|after| {
        format!(
            "{}{}",
            outputs_path(name),
            OutputsQuery {
                limit: Some(200),
                after,
                variant: variant.clone(),
            }
            .to_query()
        )
    })?;
    ctx.out.emit(&page, || {
        if page.items.is_empty() {
            println!("No output is kept.");
            return;
        }
        let rows: Vec<_> = page
            .items
            .iter()
            .map(|o| {
                vec![
                    o.run_id.to_string(),
                    variant_shown(o.variant.as_deref()),
                    o.version.to_string(),
                    if o.current { "yes" } else { "no" }.to_owned(),
                    o.file_count.to_string(),
                    crate::bundle::human_size(o.size),
                    output::clean(&o.index_file),
                    o.created_at.to_string(),
                ]
            })
            .collect();
        table(
            &[
                "RUN", "VARIANT", "VERSION", "SERVED", "FILES", "SIZE", "INDEX", "CREATED",
            ],
            &rows,
        );
    });
    Ok(())
}

pub fn runs(ctx: &Ctx, args: RunsArgs) -> Result<()> {
    let Some(command) = args.command else {
        let name = space_name(args.space.as_deref())?;
        return list(ctx, &name, args.limit);
    };
    match command {
        RunsCommand::Show { id } => {
            let client = ctx.client()?;
            let run: Run = client.get(&run_path(id))?;
            ctx.out.emit(&run, || print_run(&run));
            Ok(())
        }
        RunsCommand::Cancel { id } => {
            let client = ctx.client()?;
            let run: Run = client.call_empty(Method::Post, &cancel_path(id))?;
            ctx.out.emit(&run, || {
                match run.state {
                    Answered::Known(RunState::Cancelled) => println!("Run {id} is cancelled."),
                    Answered::Known(RunState::Running) => println!(
                        "Run {id} is being stopped; it is `cancelled` when its processes are gone."
                    ),
                    Answered::Known(_) => {
                        println!("Run {id} had ended already: it {}.", state_text(&run.state));
                        return;
                    }
                    Answered::Unknown(_) => {
                        println!("Run {id} is now `{}`.", state_word(&run.state));
                    }
                }
                // One that never began changed nothing.
                if run.is_migration() && run.started_at.is_some() {
                    println!(
                        "It is the migration of a deployment, which does not go on without it. A \
                         part of the changes may already be in the database, and the Hub does not \
                         undo them."
                    );
                }
            });
            Ok(())
        }
        RunsCommand::Log { id, follow } => {
            let client = ctx.client()?;
            if follow {
                keep_running_on_interrupt(id);
                let result = follow_log(&client, id, ctx.out.json)?;
                return ended(id, &result);
            }
            let mut stream = client.stream(&log_path(id), None)?;
            while let Ok(Some(frame)) = stream.next_frame() {
                if let Some(RunEvent::Line { text, sent }) = RunEvent::from_frame(&frame) {
                    if ctx.out.json {
                        println!("{}", sent);
                    } else {
                        println!("{}", output::clean(&text));
                    }
                }
            }
            Ok(())
        }
        RunsCommand::Outputs { space, variant } => {
            let name = space_name(space.as_deref())?;
            outputs(ctx, &name, variant)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_that_is_no_run_is_quoted_without_control_characters() {
        let Err(Failure::Unreachable(message)) = read_run(Json::from("\u{1b}[2J")) else {
            panic!("not refused");
        };
        assert!(message.starts_with("The server's answer is not a run: "));
        assert!(!message.contains(char::is_control), "{message:?}");
    }
}
