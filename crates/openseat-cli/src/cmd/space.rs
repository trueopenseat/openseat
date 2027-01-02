//! Operating a space: `status`, `logs`, `events`, `versions`, `rollback`,
//! `settings`, `secrets`, `access`, `restart` and `delete`.

use super::schedule::{changed_line, schedule_if_any};
use super::{Ctx, parse_word, prompt_secret, space_name, wait_change};
use crate::answers;
use crate::bundle::human_size;
use crate::client::{Auth, Client, Payload};
use crate::output::{self, Failure, Result, opt, table, word};
use openseat_types::api::access::{Access, AccessRule, PrincipalRef, PutAccess, access_path};
use openseat_types::api::changes::Change;
use openseat_types::api::instances::{Instance, instances_path, restart_path};
use openseat_types::api::logs::{
    EventsQuery, LogLine, LogLines, LogsQuery, SpaceEvent, events_path, logs_path,
};
use openseat_types::api::secrets::{
    DeleteSecretQuery, PutSecret, SecretBatch, SecretList, secret_path, secrets_path,
};
use openseat_types::api::spaces::{
    self, Space, SpaceKind, SpaceListQuery, SpaceState, SpaceSummary, SpaceUpdated, StateDetail,
    UpdateSpace, space_path,
};
use openseat_types::api::versions::{
    ActivateVersion, Program, Version, activate_path, versions_path,
};
use openseat_types::api::{Method, Page, PageQuery, PrincipalKind, SseFrame, Timestamp};
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, SpaceName};
use openseat_types::project::Visibility;
use openseat_types::settings::{SpaceSettings, check_env_name};
use std::collections::HashSet;
use std::io::{IsTerminal, Read};
use std::time::Duration;

/// Which space a command is about.
#[derive(clap::Args)]
pub struct SpaceArg {
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(short, long, value_name = "NAME")]
    space: Option<String>,
}

impl SpaceArg {
    pub(super) fn name(&self) -> Result<SpaceName> {
        space_name(self.space.as_deref())
    }
}

/// Whether to wait for a change that replaces instances.
#[derive(clap::Args, Default)]
pub struct WaitArg {
    /// Return at once instead of waiting until the change has ended.
    #[arg(long)]
    no_wait: bool,
}

/// Reports a change: waits for its end unless asked not to.
pub(super) fn finish_change(
    ctx: &Ctx,
    client: &Client,
    change: Change,
    wait: &WaitArg,
    done: &str,
) -> Result<()> {
    if wait.no_wait {
        ctx.out.emit(&change, || {
            println!(
                "Change {} is {}; the instances are being replaced.",
                change.id,
                word(&change.state)
            );
        });
        return Ok(());
    }
    let change = wait_change(client, &ctx.out, change)?;
    ctx.out.emit(&change, || println!("{done}"));
    Ok(())
}

// ---- status ----

#[derive(clap::Args)]
pub struct StatusArgs {
    #[command(flatten)]
    space: SpaceArg,
    /// List every space you may see.
    #[arg(long, conflicts_with = "space")]
    all: bool,
}

fn state_text(state: SpaceState) -> &'static str {
    match state {
        SpaceState::NotDeployed => "not deployed; deploy it with `openseat deploy`",
        SpaceState::Idle => "idle; an instance starts on the next request",
        SpaceState::Starting => "starting",
        SpaceState::Serving => "serving",
        SpaceState::AtCapacity => "at capacity; every slot is in use",
        SpaceState::CrashLoop => "crash loop; see `openseat logs` and `openseat events`",
        SpaceState::PlatformChanged => "platform changed; deploy it again",
        SpaceState::NoOutput => "deployed; no output yet. Start a run with `openseat run`",
        SpaceState::Ready => "ready; serving the output of its last successful run",
        SpaceState::Running => "running",
    }
}

pub fn status(ctx: &Ctx, args: StatusArgs) -> Result<()> {
    let client = ctx.client()?;
    if args.all {
        let page: Page<SpaceSummary> = client.list_all(|after| {
            format!(
                "{}{}",
                spaces::LIST.path,
                SpaceListQuery {
                    limit: Some(200),
                    after,
                    ..SpaceListQuery::default()
                }
                .to_query()
            )
        })?;
        ctx.out.emit(&page, || {
            let rows: Vec<_> = page
                .items
                .iter()
                .map(|s| {
                    vec![
                        s.name.to_string(),
                        s.content_type.clone(),
                        word(&s.state),
                        opt(s.active_version.as_ref()),
                        s.owner.clone(),
                        s.url.clone(),
                    ]
                })
                .collect();
            table(&["NAME", "TYPE", "STATE", "VERSION", "OWNER", "URL"], &rows);
        });
        return Ok(());
    }
    let name = args.space.name()?;
    let space: Space = client.get(&space_path(&name))?;
    // Listing instances needs a higher role than reading the space.
    let instances = match client.list_all::<Instance>(|after| {
        format!(
            "{}{}",
            instances_path(&name),
            PageQuery {
                limit: Some(200),
                after
            }
            .to_query()
        )
    }) {
        Ok(page) => Some(page.items),
        Err(Failure::Api(body)) if body.code == ErrorCode::AuthForbidden => None,
        Err(other) => return Err(other),
    };
    let schedule = if space.kind == Some(SpaceKind::Job) {
        schedule_if_any(&client, &name)
    } else {
        None
    };
    let warnings = newest_warnings(&client, &name);
    let program = active_program(&client, &space);
    let value = serde_json::json!({
        "space": space, "program": program, "instances": instances, "schedule": schedule,
        "warnings": warnings
    });
    ctx.out.emit(&value, || {
        println!("space:    {}", space.name);
        if let Some(title) = &space.title {
            println!("title:    {}", output::clean(title));
        }
        if space.kind.is_some() {
            println!("type:     {}", output::clean(&space.content_type));
        } else {
            println!("type:     none yet; the first deployment gives it one");
        }
        if let Some(external) = &space.external {
            println!(
                "external: {} (id {})",
                output::clean(&external.name),
                external.id
            );
        }
        if space.type_missing {
            println!(
                "          The server no longer has this content type. The space keeps running; \
                 it cannot be deployed again until the operator installs the type again."
            );
        }
        println!("state:    {}", state_text(space.state));
        if let Some(backend) = &space.backend {
            println!("backend:  {}", output::clean(backend));
        }
        if space.state_detail == Some(StateDetail::BackendMissing) {
            println!(
                "          Its backend is no longer in the server's configuration. The space \
                 is unavailable until the operator puts the entry back."
            );
        }
        if let Some(at) = space.next_probe_at {
            println!("next try: {at}");
        }
        println!("version:  {}", opt(space.active_version.as_ref()));
        if let Some(program) = &program {
            println!("program:  {}", program_text(program));
        }
        if space.kind == Some(SpaceKind::Job) {
            match &space.current_output {
                Some(current) => println!(
                    "output:   of run {} (version {})",
                    current.run_id, current.version
                ),
                None => println!("output:   none"),
            }
            if let Some(shown) = &schedule {
                println!(
                    "schedule: {} in {} ({}){}",
                    output::clean(&shown.schedule),
                    output::clean(&shown.timezone),
                    word(&shown.state),
                    shown
                        .next
                        .first()
                        .map(|at| format!(", next {}", output::clean(at)))
                        .unwrap_or_default()
                );
            }
            match &space.last_run {
                Some(run) => println!(
                    "last run: {} {}{}",
                    run.id,
                    word(&run.state),
                    run.reason.map(|r| format!(" ({r})")).unwrap_or_default()
                ),
                None => println!("last run: none"),
            }
        }
        println!("url:      {}", output::clean(&space.url));
        println!("owner:    {}", output::clean(&space.owner));
        println!("access:   {}", word(&space.visibility));
        print_safeguards(&space, &warnings);
        match &instances {
            // A script or a document has no instances, ever.
            Some(_) if space.kind == Some(SpaceKind::Job) => {
                println!("\nSee its runs with `openseat runs {}`.", space.name);
            }
            Some(list) if list.is_empty() => println!("\nNo instances."),
            Some(list) => {
                println!();
                let rows: Vec<_> = list
                    .iter()
                    .map(|i| {
                        vec![
                            i.id.to_string(),
                            word(&i.state),
                            i.version.to_string(),
                            format!("{}/{}", i.slots_in_use, i.slots),
                            i.started_at.to_string(),
                            if i.spec_current { "yes" } else { "no" }.to_owned(),
                        ]
                    })
                    .collect();
                table(
                    &[
                        "INSTANCE",
                        "STATE",
                        "VERSION",
                        "SLOTS",
                        "STARTED",
                        "CURRENT SPEC",
                    ],
                    &rows,
                );
            }
            None => {}
        }
    });
    Ok(())
}

/// Where the program of the version that the space serves came from. `None`
/// for a version that runs with an interpreter, and for a caller who may not
/// list the versions. Any other failure is said and does not end `status`.
fn active_program(client: &Client, space: &Space) -> Option<Program> {
    let active = space.active_version?;
    match find_version(client, &space.name, active) {
        Ok(version) => version.and_then(|v| v.program),
        Err(Failure::Api(body)) if body.code == ErrorCode::AuthForbidden => None,
        Err(_) => {
            eprintln!(
                "warning: the versions of `{}` could not be read, so where its program came \
                 from is not known",
                space.name
            );
            None
        }
    }
}

/// The version with this number. The list is newest first and the version
/// that serves is mostly near its start, so no page after its own is read.
fn find_version(client: &Client, name: &SpaceName, number: u32) -> Result<Option<Version>> {
    let mut after = None;
    // As in `list_all`: a list that never ends must not hold the CLI.
    for _ in 0..10_000 {
        let page: Page<Version> = client.get(&versions_page(name, after))?;
        let found = page.items.into_iter().find(|v| v.number == number);
        if found.is_some() || page.next.is_none() {
            return Ok(found);
        }
        after = page.next;
    }
    Err(Failure::unreachable(
        "the server's list did not end after 10000 pages",
    ))
}

/// Where a program came from, in one line. Of a hash it shows the first 12
/// characters; `--json` has all of it.
pub(super) fn program_text(program: &Program) -> String {
    let text = match program {
        Program::Built {
            toolchain: Some(toolchain),
        } => format!("built, Rust {toolchain}"),
        Program::Built { toolchain: None } => {
            "built, Rust of a version that is not known".to_owned()
        }
        Program::Uploaded { sha256, size, .. } => {
            let start: String = sha256.chars().take(12).collect();
            format!("uploaded, sha256 {start}…, {}", human_size(*size))
        }
        Program::Elixir { elixir: None, .. } => {
            "built, Elixir of a version that is not known".to_owned()
        }
        Program::Elixir {
            elixir: Some(elixir),
            otp: None,
        } => format!("built, Elixir {elixir}"),
        Program::Elixir {
            elixir: Some(elixir),
            otp: Some(otp),
        } => format!("built, Elixir {elixir}, Erlang/OTP {otp}"),
        Program::Unknown => "of a kind that this `openseat` does not know".to_owned(),
    };
    output::clean(&text)
}

/// The warnings of the space's newest deployment (stage 4, C21): the
/// testing line of its backend and what that backend lacks. None for a
/// space never deployed, or for a caller who may not list deployments.
fn newest_warnings(client: &Client, name: &SpaceName) -> Vec<String> {
    let path = format!(
        "{}{}",
        openseat_types::api::deployments::deployments_path(name),
        PageQuery {
            limit: Some(1),
            after: None
        }
        .to_query()
    );
    client
        .get::<Page<answers::Deployment>>(&path)
        .ok()
        .and_then(|page| page.items.into_iter().next())
        .map(|deployment| deployment.warnings)
        .unwrap_or_default()
}

/// What `openseat status` says of the space's backend (stage 4): the
/// protections it lacks, and the warnings of the newest deployment.
fn print_safeguards(space: &Space, warnings: &[String]) {
    if !space.unprotected.is_empty() {
        let names: Vec<String> = space.unprotected.iter().map(word).collect();
        println!(
            "lacks:    {}{}",
            names.join(", "),
            space
                .backend
                .as_ref()
                .map(|b| format!(" (backend `{}`)", output::clean(b)))
                .unwrap_or_default()
        );
    }
    for warning in warnings {
        println!("warning:  {}", output::clean(warning));
    }
}

// ---- logs and events ----

/// Follows an event stream for ever, reconnecting when it ends. `path` is
/// asked for the address of each connection.
fn follow(
    client: &Client,
    mut path: impl FnMut() -> String,
    mut on_frame: impl FnMut(&SseFrame),
) -> Result<()> {
    let mut failed = 0u32;
    loop {
        match client.stream(&path(), None) {
            Ok(mut stream) => {
                failed = 0;
                while let Ok(Some(frame)) = stream.next_frame() {
                    on_frame(&frame);
                }
            }
            Err(failure @ Failure::Unreachable(_)) => {
                failed += 1;
                if failed > 8 {
                    return Err(failure);
                }
            }
            Err(other) => return Err(other),
        }
        std::thread::sleep(Duration::from_millis(500 * u64::from(failed.clamp(1, 10))));
    }
}

#[derive(clap::Args)]
pub struct LogsArgs {
    #[command(flatten)]
    space: SpaceArg,
    /// Keep printing new lines until interrupted.
    #[arg(short, long)]
    follow: bool,
    /// Only this instance.
    #[arg(long, value_name = "ID")]
    instance: Option<String>,
    /// Only lines written at or after this time, like 2026-01-31T12:00:00Z.
    #[arg(long, value_name = "TIME")]
    since: Option<Timestamp>,
    /// The newest lines, at most this many (default 50, at most 200).
    #[arg(short = 'n', long)]
    limit: Option<u32>,
}

fn print_log_line(line: &LogLine, json: bool) {
    if json {
        // One object per line, so that a follower can read as it goes.
        println!("{}", serde_json::to_string(line).unwrap_or_default());
    } else {
        println!(
            "{} {} {:<6} {}",
            line.at,
            line.instance,
            word(&line.stream),
            output::clean(&line.text)
        );
    }
}

pub fn logs(ctx: &Ctx, args: LogsArgs) -> Result<()> {
    let name = args.space.name()?;
    let instance: Option<InstanceId> = args
        .instance
        .as_deref()
        .map(|id| {
            id.parse()
                .map_err(|e: openseat_types::id::InvalidId| Failure::usage(e.0))
        })
        .transpose()?;
    let client = ctx.client()?;
    let mut query = LogsQuery {
        instance,
        follow: None,
        since: args.since,
        limit: args.limit,
    };
    if !args.follow {
        let lines: LogLines = client.get(&format!("{}{}", logs_path(&name), query.to_query()))?;
        ctx.out.emit(&lines, || {
            for line in &lines.items {
                print_log_line(line, false);
            }
        });
        return Ok(());
    }
    query.follow = Some(true);
    let json = ctx.out.json;
    // A new connection sends the newest lines again. Lines of the last
    // moment seen are remembered, so that none is printed twice.
    let state = std::cell::RefCell::new((None::<Timestamp>, HashSet::<String>::new()));
    follow(
        &client,
        || {
            let mut query = query.clone();
            if let Some(last) = state.borrow().0 {
                query.since = Some(last);
            }
            format!("{}{}", logs_path(&name), query.to_query())
        },
        |frame| {
            let Ok(Some(line)) = LogLine::from_frame(frame) else {
                return;
            };
            let mut state = state.borrow_mut();
            let key = format!("{}\0{}\0{}", line.instance, word(&line.stream), line.text);
            match state.0 {
                Some(last) if line.at < last => return,
                Some(last) if line.at == last => {
                    if !state.1.insert(key) {
                        return;
                    }
                }
                _ => {
                    state.0 = Some(line.at);
                    state.1.clear();
                    state.1.insert(key);
                }
            }
            print_log_line(&line, json);
        },
    )
}

#[derive(clap::Args)]
pub struct EventsArgs {
    #[command(flatten)]
    space: SpaceArg,
    /// Keep printing new events until interrupted.
    #[arg(short, long)]
    follow: bool,
    /// Only events at or after this time, like 2026-01-31T12:00:00Z.
    #[arg(long, value_name = "TIME")]
    since: Option<Timestamp>,
    /// At most this many; by default all of them.
    #[arg(short = 'n', long)]
    limit: Option<u32>,
}

fn event_row(event: &SpaceEvent) -> Vec<String> {
    let detail = match &event.detail {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Object(map) if map.is_empty() => String::new(),
        other => other.to_string(),
    };
    vec![
        event.at.to_string(),
        event.kind.clone(),
        opt(event.reason.as_ref()),
        opt(event.actor.as_ref()),
        detail,
    ]
}

pub fn events(ctx: &Ctx, args: EventsArgs) -> Result<()> {
    let name = args.space.name()?;
    let client = ctx.client()?;
    let query = EventsQuery {
        follow: None,
        since: args.since,
        limit: args.limit,
        after: None,
    };
    if !args.follow {
        let page: Page<SpaceEvent> = match args.limit {
            Some(_) => client.get(&format!("{}{}", events_path(&name), query.to_query()))?,
            None => client.list_all(|after| {
                let query = EventsQuery {
                    limit: Some(200),
                    after,
                    ..query.clone()
                };
                format!("{}{}", events_path(&name), query.to_query())
            })?,
        };
        ctx.out.emit(&page, || {
            let rows: Vec<_> = page.items.iter().map(event_row).collect();
            table(&["TIME", "EVENT", "REASON", "BY", "DETAIL"], &rows);
        });
        return Ok(());
    }
    let json = ctx.out.json;
    let state = std::cell::RefCell::new((None::<Timestamp>, HashSet::new()));
    follow(
        &client,
        || {
            let query = EventsQuery {
                follow: Some(true),
                since: state.borrow().0.or(query.since),
                limit: query.limit,
                after: None,
            };
            format!("{}{}", events_path(&name), query.to_query())
        },
        |frame| {
            let Ok(Some(event)) = SpaceEvent::from_frame(frame) else {
                return;
            };
            let mut state = state.borrow_mut();
            if !state.1.insert(event.id) {
                return;
            }
            state.0 = Some(state.0.map_or(event.at, |last| last.max(event.at)));
            if json {
                println!("{}", serde_json::to_string(&event).unwrap_or_default());
            } else {
                println!(
                    "{}",
                    output::clean(&event_row(&event).join("  ")).trim_end()
                );
            }
        },
    )
}

// ---- versions and rollback ----

/// The path of one page of the versions of a space.
fn versions_page(name: &SpaceName, after: Option<String>) -> String {
    let query = PageQuery {
        limit: Some(200),
        after,
    };
    format!("{}{}", versions_path(name), query.to_query())
}

pub fn versions(ctx: &Ctx, args: SpaceArg) -> Result<()> {
    let name = args.name()?;
    let client = ctx.client()?;
    let page: Page<Version> = client.list_all(|after| versions_page(&name, after))?;
    // A version built on another backend than the space's cannot be
    // activated: it is marked.
    let on = if page.items.iter().any(|v| v.backend.is_some()) {
        client.get::<Space>(&space_path(&name))?.backend
    } else {
        None
    };
    let elsewhere = |v: &Version| matches!((&v.backend, &on), (Some(b), Some(s)) if b != s);
    ctx.out.emit(&page, || {
        // Only versions without an interpreter have a program to speak of.
        let programs = page.items.iter().any(|v| v.program.is_some());
        let rows: Vec<_> = page
            .items
            .iter()
            .map(|v| {
                let mut backend = v.backend.as_deref().map(output::clean).unwrap_or_default();
                if elsewhere(v) {
                    backend.push_str(" *");
                }
                let mut row = vec![
                    v.number.to_string(),
                    match (v.active, v.not_understood.is_some()) {
                        (true, true) => "active, not understood by this release",
                        (false, true) => "not understood by this release",
                        (true, false) => "active",
                        (false, false) => "",
                    }
                    .to_owned(),
                    opt(v.interpreter_version.as_ref()),
                    v.created_at.to_string(),
                    v.bundle_id.to_string(),
                    v.source
                        .as_ref()
                        .map(|s| crate::output::clean(&s.commit))
                        .unwrap_or_default(),
                    v.trigger.as_str().to_owned(),
                    backend,
                ];
                if programs {
                    row.insert(3, opt(v.program.as_ref().map(program_text).as_ref()));
                }
                row
            })
            .collect();
        let mut headers = vec![
            "VERSION",
            "",
            "INTERPRETER",
            "CREATED",
            "BUNDLE",
            "COMMIT",
            "BY",
            "BACKEND",
        ];
        if programs {
            headers.insert(3, "PROGRAM");
        }
        table(&headers, &rows);
        if page.items.iter().any(elsewhere) {
            println!(
                "* built on another backend than the space's ({}): it cannot be activated. \
                 Deploy the space again instead.",
                on.as_deref().map(output::clean).unwrap_or_default()
            );
        }
    });
    Ok(())
}

#[derive(clap::Args)]
pub struct RollbackArgs {
    /// The number of the version to activate; see `openseat versions`.
    version: u32,
    #[command(flatten)]
    space: SpaceArg,
    /// Keep the space's current settings instead of bringing back those
    /// the version was deployed with.
    #[arg(long)]
    keep_settings: bool,
    #[command(flatten)]
    wait: WaitArg,
}

pub fn rollback(ctx: &Ctx, args: RollbackArgs) -> Result<()> {
    let name = args.space.name()?;
    let client = ctx.client()?;
    let before = schedule_if_any(&client, &name);
    // A rollback stops following (`superseded`): said after it.
    let followed = client
        .get::<openseat_types::api::sources::Source>(&openseat_types::api::sources::source_path(
            &name,
        ))
        .is_ok_and(|source| source.follow);
    let change: Change = client.call(
        Method::Post,
        &activate_path(&name, args.version),
        &ActivateVersion {
            keep_settings: args.keep_settings,
        },
        None,
    )?;
    finish_change(
        ctx,
        &client,
        change,
        &args.wait,
        &format!("`{name}` now serves version {}.", args.version),
    )?;
    // The settings of a job's rollback are stored when the change is.
    let after = schedule_if_any(&client, &name);
    if !ctx.out.json
        && let Some(line) = changed_line(&name, before.as_ref(), after.as_ref())
    {
        eprintln!("{line}");
    }
    if followed && !ctx.out.json {
        eprintln!(
            "notice: `{name}` no longer follows its Git source, so the next push does not \
             replace this version. Set the source again with `--follow` to resume."
        );
    }
    Ok(())
}

// ---- settings ----

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SettingsArgs {
    #[command(subcommand)]
    command: Option<SettingsCommand>,
    /// Switch the space's access to its own state over its Hub socket:
    /// `on` or `off`. Only the owner; needs a sign-in with `openseat
    /// login` within the last 15 minutes.
    #[arg(long, value_name = "on|off", value_parser = parse_on_off)]
    self_access: Option<bool>,
    #[command(flatten)]
    space: SpaceArg,
}

pub(super) fn parse_on_off(text: &str) -> std::result::Result<bool, String> {
    match text {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("expected `on` or `off`".to_owned()),
    }
}

#[derive(clap::Subcommand)]
enum SettingsCommand {
    /// Show what is set for the space; what is not shown has its default.
    Get(SpaceArg),
    /// Set settings, as `<table>.<key>=<value>`: for example
    /// `capacity.max_instances=5`, `resources.memory=2GiB`,
    /// `launch.env.LOG_LEVEL=debug`, or `title=...`.
    Set {
        #[arg(required = true, value_name = "KEY=VALUE")]
        assignments: Vec<String>,
        #[command(flatten)]
        space: SpaceArg,
        #[command(flatten)]
        wait: WaitArg,
    },
    /// Return settings to their default, by `<table>.<key>`.
    Unset {
        #[arg(required = true, value_name = "KEY")]
        keys: Vec<String>,
        #[command(flatten)]
        space: SpaceArg,
        #[command(flatten)]
        wait: WaitArg,
    },
}

/// Builds the update for `settings set` from `KEY=VALUE` arguments. A value
/// is read as the kind its setting takes: `5` is a number for
/// `capacity.max_instances` and a text for a variable.
pub fn build_set(assignments: &[String]) -> Result<UpdateSpace> {
    let mut update = UpdateSpace::default();
    let mut tree = serde_json::Map::new();
    for assignment in assignments {
        let (key, value) = assignment.split_once('=').ok_or_else(|| {
            Failure::usage(format!(
                "`{assignment}` is not `<key>=<value>`; for example `capacity.max_instances=5`"
            ))
        })?;
        if key == "title" {
            update.title = Some(Some(value.to_owned()));
            continue;
        }
        if let Some(name) = key.strip_prefix("launch.env.") {
            check_env_name(name)?;
            let launch = tree
                .entry("launch")
                .or_insert_with(|| serde_json::json!({}));
            launch["env"][name] = serde_json::Value::String(value.to_owned());
            continue;
        }
        let not_a_setting = || {
            Failure::usage(format!(
                "`{key}` is not a setting; name one as `<table>.<key>`, for example `capacity.max_instances`, or a variable as `launch.env.<NAME>`"
            ))
        };
        let (table, field) = key
            .split_once('.')
            .filter(|(_, field)| !field.contains('.'))
            .ok_or_else(not_a_setting)?;
        let accepts = |candidate: &serde_json::Value| {
            serde_json::from_value::<SpaceSettings>(
                serde_json::json!({ table: { field: candidate } }),
            )
        };
        // The setting exists if it can be left unset.
        if key == "launch.env" || accepts(&serde_json::Value::Null).is_err() {
            return Err(not_a_setting());
        }
        let text = serde_json::Value::String(value.to_owned());
        let typed = serde_json::from_str::<serde_json::Value>(value)
            .ok()
            .filter(|v| !v.is_null());
        let chosen = match typed {
            Some(typed) if accepts(&typed).is_ok() => typed,
            _ => match accepts(&text) {
                Ok(_) => text,
                Err(e) => {
                    return Err(Failure::usage(format!(
                        "`{value}` is not a value for `{key}`: {e}"
                    )));
                }
            },
        };
        tree.entry(table).or_insert_with(|| serde_json::json!({}))[field] = chosen;
    }
    if !tree.is_empty() {
        let settings = serde_json::from_value(serde_json::Value::Object(tree))
            .map_err(|e| Failure::usage(format!("the settings are not valid: {e}")))?;
        update.settings = Some(settings);
    }
    Ok(update)
}

/// Builds the update for `settings unset`.
pub fn build_unset(keys: &[String]) -> Result<UpdateSpace> {
    let mut update = UpdateSpace::default();
    for key in keys {
        if key == "title" {
            update.title = Some(None);
        } else {
            update.unset.push(key.clone());
        }
    }
    // The same check the server makes, so that a misspelt key costs no
    // request.
    update.apply(&SpaceSettings::default())?;
    Ok(update)
}

/// Sends an update with the revision just read. When someone else changed
/// the space in between, reads again and tries once more.
fn patch_space(client: &Client, name: &SpaceName, update: &UpdateSpace) -> Result<SpaceUpdated> {
    let mut retried = false;
    loop {
        let space: Space = client.get(&space_path(name))?;
        let sent = client.send(
            Method::Patch,
            &space_path(name),
            Payload::json(update)?,
            Some(space.revision),
            Auth::Token,
        );
        match sent {
            Err(Failure::Api(body)) if body.code == ErrorCode::ConflictRevision && !retried => {
                eprintln!("The space was changed meanwhile; trying once more on its new revision.");
                retried = true;
            }
            Err(other) => return Err(other),
            Ok(reply) => {
                return match SpaceUpdated::from_response(reply.status, &reply.body) {
                    Some(Ok(updated)) => Ok(updated),
                    _ => Err(Failure::unreachable(format!(
                        "the server answered {} to a settings change in a form this CLI cannot read",
                        reply.status
                    ))),
                };
            }
        }
    }
}

fn print_settings(space: &Space) {
    match toml::to_string(&space.settings) {
        Ok(text) if text.trim().is_empty() => println!("Every setting has its default."),
        Ok(text) => print!("{text}"),
        Err(e) => eprintln!("error: the settings could not be shown: {e}"),
    }
}

pub fn settings(ctx: &Ctx, args: SettingsArgs) -> Result<()> {
    let Some(command) = args.command else {
        let Some(on) = args.self_access else {
            return Err(Failure::usage(
                "name what to do: `get`, `set`, `unset`, or `--self-access on|off`",
            ));
        };
        let name = args.space.name()?;
        let client = ctx.client()?;
        let update = UpdateSpace {
            self_access: Some(on),
            ..UpdateSpace::default()
        };
        return match patch_space(&client, &name, &update)? {
            SpaceUpdated::Space(space) => {
                ctx.out.emit(&*space, || {
                    println!(
                        "The access of space `{}` to its own state is {}.",
                        space.name,
                        if space.self_access { "on" } else { "off" }
                    );
                });
                Ok(())
            }
            SpaceUpdated::Change(change) => {
                finish_change(ctx, &client, change, &WaitArg::default(), "Changed.")
            }
        };
    };
    let (space, update, wait) = match command {
        SettingsCommand::Get(space) => {
            let name = space.name()?;
            let space: Space = ctx.client()?.get(&space_path(&name))?;
            ctx.out.emit(&space, || {
                println!("# {} (revision {})", space.name, space.revision);
                print_settings(&space);
            });
            return Ok(());
        }
        SettingsCommand::Set {
            assignments,
            space,
            wait,
        } => (space, build_set(&assignments)?, wait),
        SettingsCommand::Unset { keys, space, wait } => (space, build_unset(&keys)?, wait),
    };
    let name = space.name()?;
    let client = ctx.client()?;
    match patch_space(&client, &name, &update)? {
        SpaceUpdated::Space(space) => {
            ctx.out.emit(&*space, || {
                println!("Changed; in effect now (revision {}).", space.revision);
                print_settings(&space);
            });
            Ok(())
        }
        SpaceUpdated::Change(change) => finish_change(
            ctx,
            &client,
            change,
            &wait,
            "Changed; the instances were replaced.",
        ),
    }
}

// ---- secrets ----

#[derive(clap::Args)]
pub struct SecretsArgs {
    #[command(subcommand)]
    command: SecretsCommand,
}

#[derive(clap::Args)]
struct ForceArg {
    /// Replace the instances at once, without waiting for one with the new
    /// value to become ready first. For a space that cannot start as it is.
    /// Where several nodes serve one database, a node that cannot reach the
    /// database keeps its instances, and the old value in them, until it
    /// returns: for at most `access.max_stale`.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Subcommand)]
enum SecretsCommand {
    /// List the names of the secrets. Values are never shown.
    List(SpaceArg),
    /// Set a secret. The value is read from standard input, or asked for
    /// without echo; it is never an argument, where other users of this
    /// machine could see it. With several names, all are set in one
    /// change; from standard input, one line holds each value, in order.
    Set {
        /// The variables' names.
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
        #[command(flatten)]
        space: SpaceArg,
        #[command(flatten)]
        force: ForceArg,
        #[command(flatten)]
        wait: WaitArg,
    },
    /// Remove a secret.
    #[command(alias = "delete")]
    Unset {
        /// The variable's name.
        name: String,
        #[command(flatten)]
        space: SpaceArg,
        #[command(flatten)]
        force: ForceArg,
        #[command(flatten)]
        wait: WaitArg,
    },
}

/// With several names, one that is no variable name is a usage error,
/// so that a value given by mistake as an argument is refused before
/// anything is read or sent. A single name is checked as before, with
/// `settings.invalid`.
fn check_several_names(names: &[String]) -> Result<()> {
    // Only the shape: the Hub's other rules, such as reserved names, are
    // checked later with their own error.
    let malformed = names.iter().find(|name| {
        !(name.bytes().next().is_some_and(|b| !b.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    });
    match malformed {
        Some(_) => Err(Failure::usage(
            "not a variable name among the names: use letters, digits and `_`, not starting \
             with a digit; a value is never an argument",
        )),
        None => Ok(()),
    }
}

fn read_secret_value(name: &str) -> Result<String> {
    let value = if std::io::stdin().is_terminal() {
        prompt_secret(&format!("Value of {name}: "))?
    } else {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map_err(|e| {
            Failure::usage(format!("cannot read the value from standard input: {e}"))
        })?;
        // `echo value | openseat secrets set` ends with a line break that
        // is not part of the value.
        let text = text.strip_suffix('\n').unwrap_or(&text);
        text.strip_suffix('\r').unwrap_or(text).to_owned()
    };
    if value.is_empty() {
        return Err(Failure::usage(
            "the value is empty; to remove a secret use `openseat secrets unset`",
        ));
    }
    Ok(value)
}

/// The values of several secrets: asked for one by one at a terminal,
/// else one line each from standard input.
fn read_secret_values(names: &[String]) -> Result<Vec<String>> {
    let values = if std::io::stdin().is_terminal() {
        let mut values = Vec::with_capacity(names.len());
        for name in names {
            values.push(prompt_secret(&format!("Value of {name}: "))?);
        }
        values
    } else {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map_err(|e| {
            Failure::usage(format!("cannot read the values from standard input: {e}"))
        })?;
        let lines: Vec<String> = text
            .lines()
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .collect();
        if lines.len() != names.len() {
            return Err(Failure::usage(format!(
                "standard input has {} lines and {} names were given; give one line for each value",
                lines.len(),
                names.len()
            )));
        }
        lines
    };
    if let Some((name, _)) = names.iter().zip(&values).find(|(_, v)| v.is_empty()) {
        return Err(Failure::usage(format!(
            "the value of {name} is empty; to remove a secret use `openseat secrets unset`"
        )));
    }
    Ok(values)
}

/// Sets several secrets in one change, with the batch of stage 3b.
fn set_secrets(
    ctx: &Ctx,
    space: &SpaceName,
    names: &[String],
    force: bool,
    wait: &WaitArg,
) -> Result<()> {
    for name in names {
        check_env_name(name)?;
    }
    let mut seen = HashSet::new();
    if let Some(twice) = names.iter().find(|n| !seen.insert(n.as_str())) {
        return Err(Failure::usage(format!("{twice} is named twice")));
    }
    let values = read_secret_values(names)?;
    let client = ctx.client()?;
    let change: Change = client.call(
        Method::Put,
        &secrets_path(space),
        &SecretBatch {
            set: names.iter().cloned().zip(values).collect(),
            unset: Vec::new(),
            force,
        },
        None,
    )?;
    finish_change(
        ctx,
        &client,
        change,
        wait,
        &format!(
            "Secrets {} are set; the instances were replaced.",
            names.join(", ")
        ),
    )
}

pub fn secrets(ctx: &Ctx, args: SecretsArgs) -> Result<()> {
    match args.command {
        SecretsCommand::List(space) => {
            let name = space.name()?;
            let mut list = SecretList {
                items: Vec::new(),
                next: None,
                provided_by_hub: Vec::new(),
            };
            ctx.client()?.each_page(
                |after| {
                    format!(
                        "{}{}",
                        secrets_path(&name),
                        PageQuery {
                            limit: Some(200),
                            after
                        }
                        .to_query()
                    )
                },
                |page: SecretList| {
                    list.items.extend(page.items);
                    // The same on every page.
                    list.provided_by_hub = page.provided_by_hub;
                    page.next
                },
            )?;
            ctx.out.emit(&list, || {
                let rows: Vec<_> = list
                    .items
                    .iter()
                    .map(|s| vec![s.name.clone(), s.updated_at.to_string()])
                    .collect();
                table(&["NAME", "UPDATED"], &rows);
                // No row of the table: it is no secret that can be set anew
                // or removed.
                for name in &list.provided_by_hub {
                    println!("`{}` is provided by the Hub", output::clean(name));
                }
            });
            Ok(())
        }
        SecretsCommand::Set {
            names,
            space,
            force,
            wait,
        } => {
            let name = space.name()?;
            if names.len() > 1 {
                check_several_names(&names)?;
                return set_secrets(ctx, &name, &names, force.force, &wait);
            }
            let secret = names[0].clone();
            check_env_name(&secret)?;
            let value = read_secret_value(&secret)?;
            let client = ctx.client()?;
            let change: Change = client.call(
                Method::Put,
                &secret_path(&name, &secret),
                &PutSecret {
                    value,
                    force: force.force,
                },
                None,
            )?;
            finish_change(
                ctx,
                &client,
                change,
                &wait,
                &format!("Secret {secret} is set; the instances were replaced."),
            )
        }
        SecretsCommand::Unset {
            name: secret,
            space,
            force,
            wait,
        } => {
            let name = space.name()?;
            check_env_name(&secret)?;
            let client = ctx.client()?;
            let query = DeleteSecretQuery {
                force: force.force.then_some(true),
            };
            let change: Change = client.call_empty(
                Method::Delete,
                &format!("{}{}", secret_path(&name, &secret), query.to_query()),
            )?;
            finish_change(
                ctx,
                &client,
                change,
                &wait,
                &format!("Secret {secret} is removed; the instances were replaced."),
            )
        }
    }
}

// ---- access ----

#[derive(clap::Args)]
pub struct AccessArgs {
    #[command(subcommand)]
    command: AccessCommand,
}

#[derive(clap::Args)]
#[group(required = true, multiple = false)]
pub(super) struct PrincipalArg {
    /// A user, by name.
    #[arg(long, value_name = "NAME")]
    user: Option<String>,
    /// A group, by name.
    #[arg(long, value_name = "NAME")]
    group: Option<String>,
}

impl PrincipalArg {
    pub(super) fn principal(&self) -> (PrincipalKind, String) {
        match (&self.user, &self.group) {
            (Some(user), _) => (PrincipalKind::User, user.clone()),
            (None, group) => (PrincipalKind::Group, group.clone().unwrap_or_default()),
        }
    }
}

#[derive(clap::Subcommand)]
enum AccessCommand {
    /// Show the visibility and the rules; those that count only for members
    /// of the galaxy that owns the space are apart.
    Show(SpaceArg),
    /// Set who may open the space: private, all_users or public.
    Visibility {
        #[arg(value_parser = parse_word::<Visibility>)]
        visibility: Visibility,
        #[command(flatten)]
        space: SpaceArg,
    },
    /// Give a user or a group a space role: viewer, collaborator, owner or
    /// one an administrator made.
    Grant {
        #[command(flatten)]
        principal: PrincipalArg,
        #[arg(long)]
        role: String,
        #[command(flatten)]
        space: SpaceArg,
    },
    /// Remove the rule of a user or a group.
    Revoke {
        #[command(flatten)]
        principal: PrincipalArg,
        #[command(flatten)]
        space: SpaceArg,
    },
}

/// Reads the access, changes it and writes it back with the revision read.
/// `change` is also given the rules bound to the galaxy, which stay unless
/// the body ends them.
/// On a conflict, reads again and tries once more.
fn change_access(
    client: &Client,
    name: &SpaceName,
    change: impl Fn(&mut PutAccess, &[AccessRule]) -> Result<()>,
) -> Result<Access> {
    let mut retried = false;
    loop {
        let access: Access = client.get(&access_path(name))?;
        let mut body = PutAccess {
            visibility: access.visibility,
            rules: access.rules,
            end_bound: Vec::new(),
        };
        change(&mut body, &access.galaxy_bound)?;
        match client.call(
            Method::Put,
            &access_path(name),
            &body,
            Some(access.revision),
        ) {
            Err(Failure::Api(e)) if e.code == ErrorCode::ConflictRevision && !retried => {
                eprintln!("The space was changed meanwhile; trying once more on its new revision.");
                retried = true;
            }
            other => return other,
        }
    }
}

pub(super) fn print_rules(rules: &[AccessRule]) {
    let rows: Vec<_> = rules
        .iter()
        .map(|r| vec![word(&r.principal_kind), r.principal.clone(), r.role.clone()])
        .collect();
    table(&["KIND", "NAME", "ROLE"], &rows);
}

fn print_access(access: &Access) {
    println!("visibility: {}", word(&access.visibility));
    if access.rules.is_empty() {
        println!(
            "No rules{}; besides the visibility, only the owner has access, or the members of \
             the galaxy that owns the space.",
            if access.galaxy_bound.is_empty() {
                ""
            } else {
                " of its own"
            }
        );
    } else {
        print_rules(&access.rules);
    }
    if !access.galaxy_bound.is_empty() {
        println!(
            "\nBound to the galaxy that owns the space; each counts only while whom it names is \
             a member there:"
        );
        print_rules(&access.galaxy_bound);
    }
}

pub fn access(ctx: &Ctx, args: AccessArgs) -> Result<()> {
    let access = match args.command {
        AccessCommand::Show(space) => {
            let name = space.name()?;
            ctx.client()?.get(&access_path(&name))?
        }
        AccessCommand::Visibility { visibility, space } => {
            let name = space.name()?;
            change_access(&ctx.client()?, &name, |body, _| {
                body.visibility = visibility;
                Ok(())
            })?
        }
        AccessCommand::Grant {
            principal,
            role,
            space,
        } => {
            let name = space.name()?;
            let (kind, who) = principal.principal();
            change_access(&ctx.client()?, &name, |body, _| {
                // At most one rule for a principal.
                body.rules
                    .retain(|r| !(r.principal_kind == kind && r.principal == who));
                body.rules.push(AccessRule {
                    principal_kind: kind,
                    principal: who.clone(),
                    role: role.clone(),
                });
                Ok(())
            })?
        }
        AccessCommand::Revoke { principal, space } => {
            let name = space.name()?;
            let (kind, who) = principal.principal();
            change_access(&ctx.client()?, &name, |body, bound| {
                let of_them = |r: &AccessRule| r.principal_kind == kind && r.principal == who;
                let before = body.rules.len();
                body.rules.retain(|r| !of_them(r));
                if bound.iter().any(of_them) {
                    body.end_bound.push(PrincipalRef {
                        principal_kind: kind,
                        principal: who.clone(),
                    });
                } else if body.rules.len() == before {
                    return Err(Failure::usage(format!(
                        "there is no rule for the {} `{who}`; see `openseat access show`",
                        word(&kind)
                    )));
                }
                Ok(())
            })?
        }
    };
    ctx.out.emit(&access, || print_access(&access));
    Ok(())
}

// ---- restart and delete ----

#[derive(clap::Args)]
pub struct RestartArgs {
    #[command(flatten)]
    space: SpaceArg,
    #[command(flatten)]
    wait: WaitArg,
}

pub fn restart(ctx: &Ctx, args: RestartArgs) -> Result<()> {
    let name = args.space.name()?;
    let client = ctx.client()?;
    let change: Change = client.call_empty(Method::Post, &restart_path(&name))?;
    finish_change(
        ctx,
        &client,
        change,
        &args.wait,
        &format!("`{name}` was restarted."),
    )
}

#[derive(clap::Args)]
pub struct DeleteArgs {
    #[command(flatten)]
    space: SpaceArg,
    /// Do not ask for the space's name to confirm.
    #[arg(short, long)]
    yes: bool,
}

pub fn delete(ctx: &Ctx, args: DeleteArgs) -> Result<()> {
    let name = args.space.name()?;
    let client = ctx.client()?;
    // Read first: a space that does not exist needs no confirmation.
    let space: Space = client.get(&space_path(&name))?;
    if !args.yes {
        eprintln!(
            "This deletes the space `{name}` at {} with all its versions, settings and secrets. It cannot be undone.",
            output::clean(&space.url)
        );
        eprint!("Type the space's name to confirm: ");
        if output::read_line().as_deref().map(str::trim) != Some(name.as_str()) {
            return Err(Failure::usage(
                "the name did not match; nothing was deleted",
            ));
        }
    }
    // The Hub ends the space's runs and deployments first, and waits for a
    // move's step: the answer may take minutes (C131(7)).
    let reply = client.send_long(
        Method::Delete,
        &space_path(&name),
        Payload::Empty,
        None,
        Auth::Token,
    )?;
    // Deleted; things of it that could not be removed yet are said, and
    // `openseat admin status` names them (C126(5)).
    let waiting: Option<openseat_types::api::spaces::SpaceDeleted> =
        (reply.status == 200).then(|| reply.parse()).transpose()?;
    let json = match &waiting {
        Some(waiting) => serde_json::json!({
            "deleted": name,
            "remains": waiting.remains,
            "message": waiting.message,
        }),
        None => serde_json::json!({ "deleted": name }),
    };
    ctx.out.emit(&json, || {
        println!("Deleted `{name}`.");
        if let Some(waiting) = &waiting {
            println!("{}", output::clean(&waiting.message));
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::units::{ByteSize, Duration as SettingDuration};

    fn set(args: &[&str]) -> Result<UpdateSpace> {
        build_set(&args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn a_value_is_read_as_the_kind_its_setting_takes() {
        let update = set(&[
            "capacity.max_instances=5",
            "capacity.idle_timeout=10m",
            "resources.memory=2GiB",
            "resources.cpu=1.5",
            "launch.env.PORT=8080",
            "launch.env.GREETING=hello=world",
            "launch.command=[\"python\", \"app.py\"]",
            "title=Sales dashboard",
        ])
        .unwrap();
        let settings = update.settings.unwrap();
        assert_eq!(settings.capacity.max_instances, Some(5));
        assert_eq!(
            settings.capacity.idle_timeout,
            Some(SettingDuration::from_mins(10))
        );
        assert_eq!(settings.resources.memory, Some(ByteSize::from_gib(2)));
        assert_eq!(settings.resources.cpu, Some(1.5));
        // A variable is always a text, even when it looks like a number.
        assert_eq!(settings.launch.env["PORT"], "8080");
        assert_eq!(settings.launch.env["GREETING"], "hello=world");
        assert_eq!(
            settings.launch.command,
            Some(vec!["python".to_owned(), "app.py".to_owned()])
        );
        assert_eq!(update.title, Some(Some("Sales dashboard".to_owned())));
    }

    #[test]
    fn a_wrong_key_or_value_is_refused_before_any_request() {
        for bad in [
            "max_instances=5",
            "capacity.max_instance=5",
            "capacity.max_instances=many",
            "capacity.max_instances=-1",
            "capacity.max_instances=null",
            "capacity.max_instances",
            "launch.env=x",
            "launch.env.OPENSEAT_X=1",
            "launch.env.BAD NAME=1",
            "a.b.c=1",
        ] {
            assert!(set(&[bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn unset_names_settings_and_refuses_what_is_not_one() {
        let keys = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let update =
            build_unset(&keys(&["capacity.max_instances", "launch.env.X", "title"])).unwrap();
        assert_eq!(update.unset, ["capacity.max_instances", "launch.env.X"]);
        assert_eq!(update.title, Some(None));
        assert!(build_unset(&keys(&["capacity.nothing"])).is_err());
    }
}
