//! `openseat deploy`: bundle, upload, deploy, and follow to the end.

use super::{Ctx, read_project};
use crate::answers::{
    Deployment, DeploymentEnd, DeploymentEvent, failure_of, is_migrate, phase_note, state_word,
};
use crate::bundle::{self, RustProject, human_size};
use crate::client::{Auth, Client, Payload};
use crate::config::{DeployedSources, RememberedSource};
use crate::output::{self, Failure, Output, Result};
use openseat_types::api::bundles::{Bundle, bundles_path};
use openseat_types::api::deployments::{
    CreateDeployment, DeploymentLogQuery, DeploymentState, PhaseStatus, cancel_path,
    deployment_path, deployments_path, log_path,
};
use openseat_types::api::galaxies::spaces_path;
use openseat_types::api::roles::Answered;
use openseat_types::api::sources::{ExpectedSource, Source, source_path};
use openseat_types::api::spaces::{self, CreateSpace, Space, SpaceState, space_path};
use openseat_types::api::users::{self, User};
use openseat_types::api::{ErrorBody, Method, Phase};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::galaxies::{GalaxyName, OwnerKind};
use openseat_types::id::DeploymentId;
use openseat_types::project::ProjectFile;
use openseat_types::settings::check_env_name;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct DeployArgs {
    /// The project directory.
    #[arg(default_value = ".")]
    dir: PathBuf,
    /// Queue behind a deployment in progress instead of being refused.
    #[arg(long)]
    wait: bool,
    /// Start the deployment and return without following it.
    #[arg(long)]
    detach: bool,
    /// Follow a deployment that was started before, by its id.
    #[arg(long, value_name = "ID", conflicts_with_all = ["wait", "detach", "output"])]
    follow: Option<DeploymentId>,
    /// Cancel a deployment, by its id, until its version is being
    /// activated. The version that is active stays active.
    #[arg(long, value_name = "ID", conflicts_with_all = ["wait", "detach", "output", "follow", "from_source", "keep_settings", "galaxy", "clean_build"])]
    cancel: Option<DeploymentId>,
    /// Write the bundle to a file and stop; nothing is sent.
    #[arg(long, short, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Deploy the space's Git source instead of the directory: the Hub
    /// fetches it with your connection. Asks first, showing the source.
    #[arg(long, conflicts_with_all = ["output", "follow"])]
    from_source: bool,
    /// With --from-source: the space, instead of the one openseat.toml names.
    #[arg(long, requires = "from_source")]
    space: Option<String>,
    /// With --from-source: deploy the source as it is now without asking,
    /// though someone else set it since you last deployed from it.
    #[arg(long, requires = "from_source")]
    accept_source: bool,
    /// With --from-source: the integration the source must use, else
    /// nothing is deployed. Give all four --expect options; this is the
    /// way for CI and scripts.
    #[arg(long, value_name = "INTEGRATION", requires_all = ["from_source", "expect_repository", "expect_ref", "expect_path"])]
    expect_integration: Option<String>,
    /// With --from-source: the repository the source must have.
    #[arg(long, value_name = "REPOSITORY", requires_all = ["from_source", "expect_integration", "expect_ref", "expect_path"])]
    expect_repository: Option<String>,
    /// With --from-source: the branch or tag the source must have.
    #[arg(long = "expect-ref", value_name = "REF", requires_all = ["from_source", "expect_integration", "expect_repository", "expect_path"])]
    expect_ref: Option<String>,
    /// With --from-source: the path the source must have (`.` for the root).
    #[arg(long, value_name = "PATH", requires_all = ["from_source", "expect_integration", "expect_repository", "expect_ref"])]
    expect_path: Option<String>,
    /// Keep the space's settings as they are; only the version changes,
    /// and openseat.toml's settings are not used.
    #[arg(long, conflicts_with_all = ["output", "follow", "from_source"])]
    keep_settings: bool,
    /// Build without anything that earlier Rust builds of the space compiled.
    /// The next deployment uses it again; `openseat cache clear` removes it.
    #[arg(long, conflicts_with_all = ["output", "follow"])]
    clean_build: bool,
    /// Make the space in this galaxy if it does not exist yet. One that
    /// exists elsewhere is refused before anything is uploaded; `openseat
    /// spaces move` moves it.
    #[arg(long, value_name = "GALAXY", conflicts_with_all = ["output", "follow", "from_source"])]
    galaxy: Option<GalaxyName>,
}

/// The last lines of output kept for the report of a failure.
const TAIL_LINES: usize = 20;

/// Reconnections in a row that may fail before following is given up.
const MAX_FAILED_CONNECTS: u32 = 8;

fn seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

/// `note`: what is said behind the status, such as the time it took.
fn phase_line(out: &Output, phase: &str, status: &str, note: Option<String>) {
    out.progress(
        format!(
            "{:<9} {:<7} {}",
            output::clean(phase),
            output::clean(status),
            note.unwrap_or_default()
        )
        .trim_end(),
    );
}

/// Checks the project file as far as the CLI can, before anything is sent.
fn check_locally(file: &ProjectFile) -> Result<()> {
    if file.space.name.is_reserved() {
        return Err(Error::new(
            ErrorCode::PlanInvalidProjectFile,
            format!(
                "`{}` is a reserved name; choose another `[space] name`",
                file.space.name
            ),
        )
        .into());
    }
    for name in file.launch.env.keys() {
        check_env_name(name)?;
    }
    Ok(())
}

/// The space that exists, if the project can be deployed to it: it is in the
/// galaxy that `--galaxy` names, and has the project's type.
fn existing(space: Space, file: &ProjectFile, galaxy: Option<&GalaxyName>) -> Result<Space> {
    let name = &file.space.name;
    if let Some(galaxy) = galaxy
        && space.galaxy.as_deref() != Some(galaxy.as_str())
    {
        let next = if space.owner_kind == OwnerKind::User {
            format!("Move it with `openseat spaces move {name} --to-galaxy {galaxy}`")
        } else {
            format!(
                "{}. Then `openseat spaces move {name} --to-galaxy {galaxy}` moves it",
                super::spaces::out_of_its_galaxy(name)
            )
        };
        return Err(Failure::usage(format!(
            "the space `{name}` exists and is not in the galaxy `{galaxy}`: it belongs to `{}`. \
             --galaxy says only where a new space is made. Nothing was uploaded. {next}, or \
             deploy without --galaxy",
            output::clean(&space.owner)
        )));
    }
    // A space without a type takes the one of its first deployment.
    if space.kind.is_some() && space.content_type != file.space.content_type {
        return Err(Error::new(
            ErrorCode::DeployTypeMismatch,
            format!(
                "space `{name}` has the type `{}` and openseat.toml says `{}`",
                output::clean(&space.content_type),
                output::clean(&file.space.content_type)
            ),
        )
        .into());
    }
    Ok(space)
}

/// Reads the space, or creates it when its name is free: in the galaxy, if
/// one is named.
fn ensure_space(
    client: &Client,
    out: &Output,
    file: &ProjectFile,
    galaxy: Option<&GalaxyName>,
) -> Result<Space> {
    let name = &file.space.name;
    match client.get::<Space>(&space_path(name)) {
        Ok(space) => existing(space, file, galaxy),
        Err(Failure::Api(body)) if body.code == ErrorCode::RequestNotFound => {
            let made = client.call::<Space>(
                Method::Post,
                &galaxy.map_or_else(|| spaces::CREATE.path.to_owned(), spaces_path),
                &CreateSpace {
                    name: name.clone(),
                    content_type: file.space.content_type.clone(),
                    title: file.space.title.clone(),
                    visibility: file.access.visibility,
                    external: None,
                },
                None,
            );
            match (made, galaxy) {
                (Ok(space), None) => {
                    out.progress(&format!("Created space `{name}`."));
                    Ok(space)
                }
                (Ok(space), Some(galaxy)) => {
                    out.progress(&format!("Created space `{name}` in the galaxy `{galaxy}`."));
                    Ok(space)
                }
                // Made by somebody else since it was asked for, here or
                // elsewhere. When it still cannot be read, the caller may
                // not see it, and the Hub's refusal is all there is to say.
                (Err(Failure::Api(taken)), Some(_))
                    if taken.code == ErrorCode::ConflictNameTaken =>
                {
                    match client.get::<Space>(&space_path(name)) {
                        Ok(space) => existing(space, file, galaxy),
                        Err(_) => Err(Failure::Api(taken)),
                    }
                }
                (Err(failure), Some(_)) => Err(super::galaxy::explain(client, failure)),
                (Err(failure), None) => Err(failure),
            }
        }
        Err(other) => Err(other),
    }
}

/// What following a log has shown so far.
struct Follow {
    /// Events taken from the current connection.
    position: usize,
    /// Events shown over all connections. A new connection begins at the
    /// start of the log again, so this many are skipped.
    shown: usize,
    /// The id of the last event that had one, and its number.
    last_id: Option<String>,
    last_number: Option<u64>,
    tail: VecDeque<String>,
    started: Vec<(String, Instant)>,
    /// Whether the database is being migrated now. Ctrl-C reads it.
    migrating: Arc<AtomicBool>,
}

impl Follow {
    fn show(&mut self, out: &Output, event: DeploymentEvent) {
        match event {
            DeploymentEvent::Phase(phase) => {
                let started = phase.status == Answered::Known(PhaseStatus::Started);
                // A status of a later release need not be the end of it.
                let goes_on = started || phase.status.known().is_none();
                self.migrating
                    .store(goes_on && is_migrate(&phase.name), Ordering::SeqCst);
                if started {
                    let note = phase_note(&phase.name).map(|note| format!("({note})"));
                    phase_line(out, &phase.name, "...", note);
                    self.started.push((phase.name, Instant::now()));
                    return;
                }
                let took = phase.duration_ms.map(Duration::from_millis).or_else(|| {
                    // A word of a later release need not be an end.
                    phase.status.known()?;
                    self.started
                        .iter()
                        .rev()
                        .find(|(name, _)| *name == phase.name)
                        .map(|(_, at)| at.elapsed())
                });
                let word = match &phase.status {
                    Answered::Known(PhaseStatus::Succeeded) => "done",
                    Answered::Known(_) => "failed",
                    Answered::Unknown(word) => word,
                };
                phase_line(out, &phase.name, word, took.map(seconds));
            }
            DeploymentEvent::Line(line) => {
                let text = output::clean(&line);
                out.progress(&format!("  | {text}"));
                if self.tail.len() == TAIL_LINES {
                    self.tail.pop_front();
                }
                self.tail.push_back(text);
            }
            DeploymentEvent::Result(_) => {}
        }
    }
}

/// Follows a deployment's log to its `result` event, reconnecting when the
/// connection ends early.
fn follow_log(
    client: &Client,
    out: &Output,
    id: DeploymentId,
    migrating: Arc<AtomicBool>,
) -> Result<(DeploymentEnd, Follow)> {
    let path = format!(
        "{}{}",
        log_path(id),
        DeploymentLogQuery { follow: Some(true) }.to_query()
    );
    let mut state = Follow {
        position: 0,
        shown: 0,
        last_id: None,
        last_number: None,
        tail: VecDeque::new(),
        started: Vec::new(),
        migrating,
    };
    let mut failed_connects = 0;
    // Set once the deployment is known to have ended: the next connection
    // then holds the whole log, and is the last one tried.
    let mut ended: Option<Deployment> = None;
    loop {
        match client.stream(&path, state.last_id.as_deref()) {
            Ok(mut stream) => {
                failed_connects = 0;
                state.position = 0;
                while let Ok(Some(frame)) = stream.next_frame() {
                    let Some(event) = DeploymentEvent::from_frame(&frame) else {
                        // An event type of a later release, or one that
                        // cannot be read: skipped, as the API asks.
                        continue;
                    };
                    state.position += 1;
                    if let DeploymentEvent::Result(result) = event {
                        return Ok((result, state));
                    }
                    // A server that resumes after `Last-Event-ID` numbers
                    // its events; one that begins again, as this API does,
                    // is told apart by position.
                    let number = frame.id.as_deref().and_then(|i| i.parse::<u64>().ok());
                    let seen = match (number, state.last_number) {
                        (Some(n), Some(last)) => n <= last,
                        (Some(_), None) => false,
                        (None, _) => state.position <= state.shown,
                    };
                    if seen {
                        continue;
                    }
                    state.shown = state.shown.max(state.position);
                    if number.is_some() {
                        state.last_number = number;
                        state.last_id = frame.id.clone();
                    }
                    state.show(out, event);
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
        if let Some(deployment) = ended {
            // The whole log was read and had no result: the record says how
            // it ended.
            return Ok((
                DeploymentEnd {
                    state: deployment.state,
                    error: deployment.error,
                },
                state,
            ));
        }
        let pause = Duration::from_millis(200 * (1 << failed_connects.min(5)));
        std::thread::sleep(pause.min(Duration::from_secs(5)));
        match client.get::<Deployment>(&deployment_path(id)) {
            Ok(deployment) if deployment.is_over() => ended = Some(deployment),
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

fn follow_hint(id: DeploymentId) -> String {
    format!(
        "Deployment {id} continues on the server. Follow it with `openseat deploy --follow {id}`."
    )
}

/// What Ctrl-C says: nothing is cancelled by it.
fn stopped_hint(id: DeploymentId, migrating: bool) -> String {
    let mut hint = format!(
        "{} Cancel it with `openseat deploy --cancel {id}`.",
        follow_hint(id)
    );
    if migrating {
        hint.push_str(
            " It is migrating the database: after a cancel, a part of the changes may already be \
             in the database, and the Hub does not undo them.",
        );
    }
    hint
}

/// `--cancel`: asks the Hub to stop a deployment, and says what came of it.
/// Does not wait for the end.
fn cancel(ctx: &Ctx, id: DeploymentId) -> Result<()> {
    let client = ctx.client()?;
    let deployment: Deployment = client.call_empty(Method::Post, &cancel_path(id))?;
    ctx.out.emit(&deployment, || {
        match deployment.state.known() {
            Some(DeploymentState::Cancelled) => println!("Deployment {id} is cancelled."),
            Some(DeploymentState::Activating) => {
                println!("Deployment {id} is not cancelled: its version is being activated.");
            }
            Some(state) if state.can_cancel() => println!(
                "Deployment {id} is being stopped; it is `cancelled` when the step under way has \
                 ended."
            ),
            _ if deployment.is_over() => println!(
                "Deployment {id} had ended already: it is `{}`.",
                state_word(&deployment.state)
            ),
            _ => println!(
                "Deployment {id} is now `{}`.",
                state_word(&deployment.state)
            ),
        }
        let stops = deployment
            .state
            .known()
            .is_some_and(|state| state == DeploymentState::Cancelled || state.can_cancel());
        if stops && deployment.phase.as_deref().is_some_and(is_migrate) {
            println!(
                "It was migrating the database: a part of the changes may already be in the \
                 database, and the Hub does not undo them."
            );
        }
    });
    Ok(())
}

/// Follows a deployment to its end and reports how it ended.
fn follow(ctx: &Ctx, client: &Client, deployment: &Deployment, had_version: bool) -> Result<()> {
    let id = deployment.id;
    let migrating = Arc::new(AtomicBool::new(false));
    let now = migrating.clone();
    // Ctrl-C ends the CLI, not the deployment. A handler that cannot be
    // installed changes nothing about that.
    let _ = ctrlc::set_handler(move || {
        let hint = stopped_hint(id, now.load(Ordering::SeqCst));
        eprintln!("\nStopped following. {hint}");
        std::process::exit(130);
    });
    let (result, state) = follow_log(client, &ctx.out, id, migrating).inspect_err(|_| {
        eprintln!("{}", follow_hint(id));
    })?;
    // The record has the version number; the result event does not.
    let record = client.get::<Deployment>(&deployment_path(id)).ok();

    let ended = result.state.known();
    if ended == Some(DeploymentState::Succeeded) {
        let space = client.get::<Space>(&space_path(&deployment.space));
        let record = record.unwrap_or_else(|| {
            let mut record = deployment.clone();
            record.state = result.state;
            record
        });
        if ctx.out.json {
            output::print_json(&record);
            return Ok(());
        }
        match record.version {
            Some(version) => println!("Deployed `{}`, version {version}.", record.space),
            None => println!("Deployed `{}`.", record.space),
        }
        match space {
            // A script is deployed and then run; it has no page to show.
            Ok(space) if space.state == SpaceState::NoOutput => println!(
                "Nothing has run yet. Start a run with `openseat run {}`.",
                space.name
            ),
            Ok(space) => println!("{}", output::clean(&space.url)),
            Err(failure) => {
                eprintln!("The deployment succeeded, but the space's address could not be read:");
                ctx.out.failure(&failure);
            }
        }
        return Ok(());
    }

    let recorded = record.as_ref().and_then(|d| d.error.clone());
    let mut error = result.error.or(recorded).unwrap_or_else(|| {
        let (code, message) = match &result.state {
            Answered::Known(DeploymentState::Cancelled) => (
                ErrorCode::DeployCancelled,
                "The deployment was cancelled.".to_owned(),
            ),
            Answered::Known(_) => (
                ErrorCode::DeployInterrupted,
                "The deployment failed and the server gave no reason.".to_owned(),
            ),
            Answered::Unknown(_) => (
                ErrorCode::DeployInterrupted,
                format!(
                    "the deployment ended in the state `{}`, which this `openseat` does not \
                     know, and the server gave no reason",
                    state_word(&result.state)
                ),
            ),
        };
        serde_json::json!(ErrorBody::from(Error::new(code, message)))
    });
    if !error.is_object() {
        // Of a later release, or of no Hub: what it says is kept.
        let message = match error {
            serde_json::Value::String(text) => text,
            other => other.to_string(),
        };
        error = serde_json::json!({ "code": "unknown", "message": message });
    }
    if error["phase"].is_null() {
        error["phase"] = record.as_ref().and_then(|d| d.phase.clone()).into();
    }
    if error["log_tail"].as_array().is_none_or(Vec::is_empty) {
        error["log_tail"] = state.tail.into_iter().collect::<Vec<_>>().into();
    }
    if had_version && !ctx.out.json {
        let how = match ended {
            Some(DeploymentState::Cancelled) => "was cancelled",
            Some(_) => "failed",
            None => "did not succeed",
        };
        eprintln!(
            "The deployment {how}. The version that was active before stays active: the \
             space keeps serving what it served."
        );
    }
    Err(failure_of(error))
}

pub fn deploy(ctx: &Ctx, args: DeployArgs) -> Result<()> {
    if let Some(id) = args.cancel {
        return cancel(ctx, id);
    }
    if let Some(id) = args.follow {
        let client = ctx.client()?;
        let deployment: Deployment = client.get(&deployment_path(id))?;
        return follow(ctx, &client, &deployment, false);
    }

    if args.from_source {
        return deploy_from_source(ctx, &args);
    }

    // Everything that can be checked here is checked before the upload.
    let file = read_project(&args.dir)?;
    check_locally(&file)?;
    let rust = RustProject::of(&file);
    let binary = rust.and_then(|r| r.binary);
    let tree = bundle::walk_project(&args.dir, &file)?;
    if tree.cargo_target {
        let except = binary
            .filter(|b| b.starts_with("target/") && tree.has(b))
            .map(|b| format!(", except {b}"))
            .unwrap_or_default();
        eprintln!("Left out target/{except}: Cargo builds there.");
    }
    if let Some((last, others)) = tree.mix_made.split_last() {
        let others = match others {
            [] => String::new(),
            others => format!("{} and ", others.join(", ")),
        };
        eprintln!(
            "Left out {others}{last}: the Hub's build of an Elixir project uses none of these."
        );
    }
    for path in &tree.secrets {
        eprintln!(
            "Left out {path}: its name says it holds secrets. Set them with `openseat secrets set`."
        );
    }
    for path in &tree.too_large {
        eprintln!(
            "Left out {path}: it is larger than {}.",
            human_size(bundle::MAX_FILE_SIZE)
        );
    }
    // A project that brings its program is not built.
    if rust.is_some_and(|r| r.binary.is_none())
        && let Some(warning) = bundle::cargo_lock_warning(&args.dir, &tree)
    {
        eprintln!("warning: {warning}");
    }
    let archive = bundle::build(&tree)?;
    let summary = format!(
        "{} files, {} packed",
        tree.entries.len(),
        human_size(archive.len() as u64)
    );
    if let Some(path) = &args.output {
        std::fs::write(path, &archive)
            .map_err(|e| Failure::usage(format!("cannot write {}: {e}", path.display())))?;
        let value = serde_json::json!({
            "path": path.display().to_string(),
            "files": tree.entries.iter().map(|e| &e.rel).collect::<Vec<_>>(),
            "size": archive.len(),
            "skipped": tree.secrets.iter().chain(&tree.too_large).collect::<Vec<_>>(),
        });
        ctx.out.emit(&value, || {
            println!("Wrote {} ({summary}).", path.display());
        });
        return Ok(());
    }

    let client = ctx.client()?;
    if !client
        .meta
        .project_schema_versions
        .contains(&file.schema_version)
    {
        return Err(Failure::unreachable(format!(
            "the server at {} does not accept schema_version = {} of openseat.toml; install the CLI release that matches the server",
            client.server, file.schema_version
        )));
    }
    if args.galaxy.is_some() {
        client.require_galaxies()?;
    }
    if let Some(limits) = &client.meta.limits {
        bundle::check_limits(&tree, archive.len() as u64, limits)?;
    }
    let space = ensure_space(&client, &ctx.out, &file, args.galaxy.as_ref())?;
    let had_version = space.active_version.is_some();

    let started = Instant::now();
    let upload = client
        .send(
            Method::Post,
            &bundles_path(&file.space.name),
            Payload::Bundle(&archive),
            None,
            Auth::Token,
        )
        .and_then(|reply| reply.parse::<Bundle>());
    let uploaded = match upload {
        Ok(uploaded) => uploaded,
        Err(Failure::Api(mut body)) => {
            let took = Some(seconds(started.elapsed()));
            phase_line(&ctx.out, Phase::Upload.as_str(), "failed", took);
            body.phase.get_or_insert(Phase::Upload);
            return Err(Failure::Api(body));
        }
        Err(other) => return Err(other),
    };
    ctx.out.progress(&format!(
        "{:<9} {:<7} {} ({summary}{})",
        Phase::Upload.as_str(),
        "done",
        seconds(started.elapsed()),
        if uploaded.existing {
            "; the server has this bundle already"
        } else {
            ""
        }
    ));

    let deployment: Deployment = client.call(
        Method::Post,
        &deployments_path(&file.space.name),
        &CreateDeployment {
            bundle_id: Some(uploaded.id),
            from_source: None,
            wait: args.wait,
            foreign_bundle_id: None,
            keep_settings: args.keep_settings,
            clean_build: args.clean_build,
        },
        None,
    )?;
    if args.detach {
        ctx.out.emit(&deployment, || {
            print_warnings(&deployment);
            println!("{}", follow_hint(deployment.id));
        });
        return Ok(());
    }
    follow(ctx, &client, &deployment, had_version)
}

/// The warnings of a deployment that is not followed (stage 4, C21): its
/// log says them at the start of the plan phase.
fn print_warnings(deployment: &Deployment) {
    for warning in &deployment.warnings {
        eprintln!("warning: {}", crate::output::clean(warning));
    }
}

/// Whether `deploy --from-source` must have the caller confirm the
/// source (stage 2b §4): when someone else set it since the caller last
/// deployed from it with this profile.
pub fn must_confirm(source: &Source, me: &str, remembered: Option<&RememberedSource>) -> bool {
    if source.set_by == me {
        return false;
    }
    let same = remembered.is_some_and(|r| {
        r.integration == source.integration
            && r.repository == source.repository
            && r.git_ref == source.git_ref
            && r.path == source.path
            && r.set_by == source.set_by
            && r.set_at == source.set_at
            && r.deployed_by == me
    });
    !same
}

/// `deploy --from-source`: the Hub fetches the space's Git source with
/// the caller's connection and deploys it, if the source is still the one
/// the caller saw (B7).
fn deploy_from_source(ctx: &Ctx, args: &DeployArgs) -> Result<()> {
    let space = match &args.space {
        Some(name) => super::space_name(Some(name))?,
        None => read_project(&args.dir)?.space.name,
    };
    let target = ctx.overrides.resolve()?;
    let client = Client::connect(&target)?;
    let mut shown_source = None;
    let expected = match (
        &args.expect_integration,
        &args.expect_repository,
        &args.expect_ref,
        &args.expect_path,
    ) {
        (Some(integration), Some(repository), Some(git_ref), Some(path)) => ExpectedSource {
            integration: Some(integration.clone()),
            repository: repository.clone(),
            git_ref: git_ref.clone(),
            path: path.clone(),
        },
        _ => {
            let source: Source = client
                .get(&source_path(&space))
                .map_err(|e| super::integrations::older_hub(&client, e))?;
            let shown = format!(
                "{} `{}` at `{}`, path `{}` (set by {})",
                output::clean(&source.integration),
                output::clean(&source.repository),
                output::clean(&source.git_ref),
                output::clean(&source.path),
                output::clean(&source.set_by),
            );
            let me: User = client.get(users::ME.path)?;
            let remembered = DeployedSources::path()
                .ok()
                .map(|p| DeployedSources::load_from(&p))
                .unwrap_or_default();
            let ask = must_confirm(
                &source,
                &me.name,
                remembered.get(&target.profile, &client.server, space.as_str()),
            );
            if ask && !args.accept_source {
                if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                    return Err(Failure::usage(format!(
                        "the source of `{space}` is {shown}, set by someone else since you last \
                         deployed from it; confirm it with --accept-source, or give \
                         --expect-integration, --expect-repository, --expect-ref and \
                         --expect-path"
                    )));
                }
                if !output::confirm(&format!(
                    "The source was set by someone else since you last deployed from it. \
                     Deploy `{space}` from {shown}?"
                )) {
                    return Err(Failure::usage("not confirmed; nothing was deployed"));
                }
            }
            let expected = ExpectedSource {
                integration: Some(source.integration.clone()),
                repository: source.repository.clone(),
                git_ref: source.git_ref.clone(),
                path: source.path.clone(),
            };
            shown_source = Some((source, me.name));
            expected
        }
    };
    let had_version = client
        .get::<Space>(&space_path(&space))?
        .active_version
        .is_some();
    ctx.out.progress(&format!(
        "Fetching `{}` at `{}` on the Hub...",
        output::clean(&expected.repository),
        output::clean(&expected.git_ref)
    ));
    // The Hub answers once it has fetched the repository, which may take
    // longer than an ordinary call.
    let deployment: Deployment = client.call_fetching(
        Method::Post,
        &deployments_path(&space),
        &CreateDeployment {
            bundle_id: None,
            from_source: Some(expected),
            wait: args.wait,
            foreign_bundle_id: None,
            keep_settings: false,
            clean_build: args.clean_build,
        },
    )?;
    // Remembered once the Hub accepted it: the next deployment from the
    // same source, set by the same person, is not asked about again.
    if let Some((source, deployed_by)) = shown_source
        && let Ok(path) = DeployedSources::path()
    {
        let mut remembered = DeployedSources::load_from(&path);
        remembered.set(
            &target.profile,
            space.as_str(),
            RememberedSource {
                server: client.server.clone(),
                integration: source.integration,
                repository: source.repository,
                git_ref: source.git_ref,
                path: source.path,
                set_by: source.set_by,
                set_at: source.set_at,
                deployed_by,
            },
        );
        if remembered.save_to(&path).is_err() {
            eprintln!(
                "warning: {} could not be written; the next deployment from this source asks again",
                path.display()
            );
        }
    }
    if let Some(source) = &deployment.source {
        ctx.out.progress(&format!(
            "Deploying commit {} of `{}` at `{}`.",
            output::clean(&source.commit),
            output::clean(&source.repository),
            output::clean(&source.git_ref)
        ));
    }
    if args.detach {
        ctx.out.emit(&deployment, || {
            print_warnings(&deployment);
            println!("{}", follow_hint(deployment.id));
        });
        return Ok(());
    }
    follow(ctx, &client, &deployment, had_version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::api::Timestamp;

    fn source(set_by: &str, set_at: i64) -> Source {
        Source {
            integration: "gh".into(),
            repository: "acme/app".into(),
            git_ref: "main".into(),
            path: ".".into(),
            set_by: set_by.into(),
            set_at: Timestamp::from_millis(set_at),
            follow: false,
            tried_commit: None,
            tries: 0,
            tried_given_up: false,
            stopped_reason: None,
        }
    }

    fn remembered(of: &Source) -> RememberedSource {
        RememberedSource {
            server: "https://hub".into(),
            integration: of.integration.clone(),
            repository: of.repository.clone(),
            git_ref: of.git_ref.clone(),
            path: of.path.clone(),
            set_by: of.set_by.clone(),
            set_at: of.set_at,
            deployed_by: "alice".into(),
        }
    }

    #[test]
    fn the_source_is_confirmed_only_when_someone_else_set_it_since() {
        // Set by the caller: never asked.
        assert!(!must_confirm(&source("alice", 1), "alice", None));
        // Set by someone else, never deployed from: asked.
        let bobs = source("bob", 1);
        assert!(must_confirm(&bobs, "alice", None));
        // Deployed from it since: not asked again.
        assert!(!must_confirm(&bobs, "alice", Some(&remembered(&bobs))));
        // Bob set it again, even to the same values: asked.
        assert!(must_confirm(
            &source("bob", 2),
            "alice",
            Some(&remembered(&bobs))
        ));
        let mut other = bobs.clone();
        other.integration = "gl".into();
        assert!(must_confirm(&other, "alice", Some(&remembered(&bobs))));
        // Another user of the same profile has not seen it.
        assert!(must_confirm(&bobs, "dave", Some(&remembered(&bobs))));
    }
}
