//! `galaxy volume`: the volumes of a galaxy, and the spaces that mount them
//! (design `galaxies.md`, part A §5 and §8).
//!
//! Making, measuring and removing storage can take long. A request that asks
//! for it waits as long as an upload does, and one whose answer is lost is
//! not sent again: the volume is read, and the failure says what it is now.

use super::space::{WaitArg, finish_change, parse_on_off};
use super::spaces::{confirm, in_its_time, unclear};
use super::{Ctx, parse_word};
use crate::bundle::human_size;
use crate::client::{Auth, Client, Payload, Reply};
use crate::output::{self, Failure, Result, table, word};
use openseat_types::api::Method;
use openseat_types::api::changes::Change;
use openseat_types::api::galaxies::{
    CreateVolume, Mount, NoFields, PutMount, QuotaMethod, UpdateVolume, Volume, VolumeState,
    mount_path, restore_volume_path, volume_path, volumes_path,
};
use openseat_types::config::BackendKind;
use openseat_types::error::{Error, ErrorCode, Fault};
use openseat_types::galaxies::{GalaxyName, VolumeName};
use openseat_types::id::SpaceName;
use openseat_types::units::ByteSize;
use serde::Deserialize;
use std::time::{Duration, Instant};

/// How long the command waits for a volume that is being made.
const MAKING: Duration = Duration::from_secs(1800);

/// Which volume a command is about.
#[derive(clap::Args)]
pub(super) struct VolumeArg {
    #[arg(value_name = "GALAXY")]
    galaxy: GalaxyName,
    #[arg(value_name = "VOLUME")]
    volume: VolumeName,
}

#[derive(clap::Subcommand)]
pub(super) enum VolumeCommand {
    /// List the volumes of a galaxy: their size, what they hold, their state
    /// and how many spaces mount them.
    List {
        #[arg(value_name = "GALAXY")]
        galaxy: GalaxyName,
    },
    /// Show one volume, and the spaces that mount it.
    Show {
        #[command(flatten)]
        at: VolumeArg,
        /// Measure now what the volume holds, instead of showing the last
        /// measurement. Can take long for many files; needs
        /// `galaxy.volumes.manage`.
        #[arg(long)]
        measure: bool,
    },
    /// Make a volume, and wait until its storage is there.
    Create {
        #[command(flatten)]
        at: VolumeArg,
        /// The most it may hold, for example `50GiB`.
        #[arg(long, value_name = "SIZE", value_parser = parse_quota)]
        size: u64,
        /// The kind of backend whose spaces mount it: `systemd`, `podman` or
        /// `process`. It never changes.
        #[arg(long, value_name = "KIND", value_parser = parse_word::<BackendKind>)]
        kind: BackendKind,
        /// The backend entry of the Hub's configuration, for a `podman`
        /// volume.
        #[arg(long, value_name = "BACKEND")]
        backend: Option<String>,
        /// Whether several spaces may mount it to write at once; `off` when
        /// absent.
        #[arg(long, value_name = "on|off", value_parser = parse_on_off)]
        shared_writers: Option<bool>,
        /// Return at once instead of waiting until the storage is there.
        #[arg(long)]
        no_wait: bool,
    },
    /// Change how much a volume may hold, or whether several spaces may
    /// write.
    Resize {
        #[command(flatten)]
        at: VolumeArg,
        #[command(flatten)]
        change: ResizeArg,
    },
    /// Delete a volume that no space mounts. Says how long it can be
    /// restored, and asks first.
    Delete {
        #[command(flatten)]
        at: VolumeArg,
        /// Do not ask to confirm.
        #[arg(short, long)]
        yes: bool,
    },
    /// Bring back a deleted volume whose data is not removed yet. Needs
    /// `server.galaxies.manage`.
    Restore(VolumeArg),
    /// Mount a volume in a space of the galaxy, or change its mount there.
    /// Replaces the instances of the space.
    Mount {
        #[command(flatten)]
        at: VolumeArg,
        #[arg(value_name = "SPACE")]
        space: SpaceName,
        /// Where the space sees the volume, below `/mnt`; `/mnt/<VOLUME>`
        /// when absent.
        #[arg(value_name = "PATH")]
        path: Option<String>,
        /// The space reads the volume and cannot write to it.
        #[arg(long)]
        read_only: bool,
        #[command(flatten)]
        wait: WaitArg,
    },
    /// Take a volume from a space that mounts it. Its data stays. Replaces
    /// the instances of the space.
    Unmount {
        #[command(flatten)]
        at: VolumeArg,
        #[arg(value_name = "SPACE")]
        space: SpaceName,
        #[command(flatten)]
        wait: WaitArg,
    },
}

#[derive(clap::Args)]
#[group(required = true, multiple = true)]
pub(super) struct ResizeArg {
    /// The most it may hold, for example `50GiB`. A lower one is
    /// refused while the volume is over its quota.
    #[arg(long, value_name = "SIZE", value_parser = parse_quota)]
    size: Option<u64>,
    /// Whether several spaces may mount it to write at once.
    #[arg(long, value_name = "on|off", value_parser = parse_on_off)]
    shared_writers: Option<bool>,
}

fn parse_quota(text: &str) -> std::result::Result<u64, String> {
    let size: ByteSize = text.parse().map_err(|e| format!("{e}"))?;
    match size.as_bytes() {
        0 => Err("a volume holds more than nothing".to_owned()),
        bytes => Ok(bytes),
    }
}

// ---- requests ----

impl VolumeArg {
    fn path(&self) -> String {
        volume_path(&self.galaxy, &self.volume)
    }

    fn mount_path(&self, space: &SpaceName) -> String {
        mount_path(&self.galaxy, &self.volume, space)
    }

    fn read(&self, client: &Client) -> Result<Volume> {
        client.get(&self.path())
    }

    /// The volume after a failure: `None` when there is none.
    fn read_if_there(&self, client: &Client) -> Result<Option<Volume>> {
        match self.read(client) {
            Ok(volume) => Ok(Some(volume)),
            Err(failure) if is_absent(&failure) => Ok(None),
            Err(failure) => Err(failure),
        }
    }

    fn show(&self) -> String {
        format!(
            "`openseat galaxy volume show {} {}`",
            self.galaxy, self.volume
        )
    }

    fn restore(&self) -> String {
        format!(
            "`openseat galaxy volume restore {} {}`",
            self.galaxy, self.volume
        )
    }
}

fn is_absent(failure: &Failure) -> bool {
    matches!(failure, Failure::Api(body) if body.code == ErrorCode::VolumeNotFound)
}

/// Sends a change, and waits for its answer as long as storage may take.
fn send(client: &Client, method: Method, path: &str, revision: Option<i64>) -> Result<Reply> {
    client.send_long(method, path, Payload::Empty, revision, Auth::Token)
}

/// Prints what the Hub warns of beside the volume it answers with.
fn print_warnings(reply: &Reply) {
    #[derive(Deserialize)]
    struct Said {
        #[serde(default)]
        warnings: Vec<String>,
    }
    if let Ok(said) = reply.parse::<Said>() {
        for warning in &said.warnings {
            eprintln!("warning: {}", output::clean(warning));
        }
    }
}

/// The volume of an answer, after its warnings are printed.
fn answered(reply: &Reply) -> Result<Volume> {
    print_warnings(reply);
    reply.parse()
}

/// The end of a command whose answer does not say what the Hub did. The
/// volume is read once; `now` says what it tells, and whoever reads the
/// failure is not told to repeat the command blindly. A plain refusal stays
/// as it is.
fn looked_up(
    client: &Client,
    at: &VolumeArg,
    failure: Failure,
    done: &str,
    now: impl Fn(Option<&Volume>) -> Found,
) -> Failure {
    if !unclear(&failure) {
        return failure;
    }
    let not_known = format!(
        "It is not known whether the volume `{}` was {done}.",
        at.volume
    );
    let look = format!(
        "The Hub may still be at it: look with {} before you try again.",
        at.show()
    );
    failure.advised(match at.read_if_there(client) {
        Ok(volume) => match now(volume.as_ref()) {
            Found::Done(text) => text,
            Found::Open(text) => format!("{not_known} A moment later {text}. {look}"),
        },
        Err(_) => format!("{not_known} {look}"),
    })
}

/// What a volume that was read after a lost answer tells.
enum Found {
    /// The change was made.
    Done(String),
    /// It was not, or not yet.
    Open(String),
}

// ---- showing ----

/// Whether it holds more than it may. A volume that cannot be measured counts
/// as over its quota too.
fn is_over(volume: &Volume) -> bool {
    volume.state == VolumeState::OverQuota || volume.used.is_some_and(|used| used > volume.quota)
}

fn state_text(volume: &Volume) -> String {
    match (volume.state, is_over(volume)) {
        (VolumeState::OverQuota | VolumeState::Ready, true) => "OVER QUOTA".to_owned(),
        (state, true) => format!("{}, OVER QUOTA", word(&state)),
        (state, false) => word(&state),
    }
}

fn kind_text(volume: &Volume) -> String {
    match &volume.backend {
        Some(backend) => format!("{} ({backend})", volume.kind.as_str()),
        None => volume.kind.as_str().to_owned(),
    }
}

fn writers(volume: &Volume) -> &'static str {
    if volume.shared_writers {
        "several spaces at once"
    } else {
        "one space at a time"
    }
}

fn mode(read_only: bool) -> &'static str {
    if read_only {
        "read-only"
    } else {
        "read and write"
    }
}

fn mounted_at(mount: &Mount) -> String {
    format!(
        "at `{}`, {}",
        output::clean(&mount.path),
        mode(mount.read_only)
    )
}

/// The volumes of the galaxy, in every state.
pub(super) fn volumes_of(client: &Client, galaxy: &GalaxyName) -> Result<Vec<Volume>> {
    client.get(&volumes_path(galaxy))
}

pub(super) fn print_volumes(volumes: &[Volume]) {
    let rows: Vec<_> = volumes
        .iter()
        .map(|v| {
            let quota = human_size(v.quota);
            vec![
                v.name.to_string(),
                kind_text(v),
                match v.method {
                    QuotaMethod::Hard => quota,
                    QuotaMethod::Measured => format!("{quota}, not enforced"),
                    QuotaMethod::Unknown => format!("{quota}, unknown method"),
                },
                v.used.map_or_else(|| "-".to_owned(), human_size),
                state_text(v),
                v.mounts.len().to_string(),
            ]
        })
        .collect();
    table(&["NAME", "KIND", "QUOTA", "USED", "STATE", "MOUNTS"], &rows);
}

fn print_volume(galaxy: &GalaxyName, volume: &Volume) {
    println!("volume:   {}", volume.name);
    println!("galaxy:   {galaxy}");
    let kind = volume.kind.as_str();
    match &volume.backend {
        Some(backend) => println!("kind:     {kind}, backend `{}`", output::clean(backend)),
        None => println!("kind:     {kind}"),
    }
    let refused = if is_over(volume) {
        ": a new mount that writes and a lower quota are refused"
    } else {
        ""
    };
    println!("state:    {}{refused}", state_text(volume));
    let kept = match volume.method {
        QuotaMethod::Hard => "enforced: a write above it fails",
        QuotaMethod::Measured => {
            "NOT enforced: the use is only measured, and a write above it is not stopped"
        }
        QuotaMethod::Unknown => "how it is kept is not known to this release of the command",
    };
    println!("quota:    {}, {kept}", human_size(volume.quota));
    let used = match (volume.used, volume.measured_at) {
        (Some(used), Some(at)) => format!("{}, measured {at}", human_size(used)),
        (Some(used), None) => human_size(used),
        (None, _) if volume.state == VolumeState::OverQuota => {
            "could not be measured, which counts as over quota".to_owned()
        }
        (None, _) => "not measured yet".to_owned(),
    };
    println!("used:     {used}");
    println!("writers:  {}", writers(volume));
    println!(
        "unshared: {}",
        match volume.unshared_files {
            Some(1) => "1 file that other spaces cannot use".to_owned(),
            Some(files) => format!("{files} files that other spaces cannot use"),
            None => "not measured yet".to_owned(),
        }
    );
    println!("revision: {}", volume.revision);
    if let Some(until) = volume.delete_after {
        println!("restore:  until {until}; then what is in it is removed");
    }
    if volume.mounts.is_empty() {
        println!("mounts:   none");
        return;
    }
    println!("mounts:");
    let rows: Vec<_> = volume
        .mounts
        .iter()
        .map(|m| {
            vec![
                m.space.to_string(),
                m.path.clone(),
                mode(m.read_only).to_owned(),
            ]
        })
        .collect();
    table(&["SPACE", "PATH", "MODE"], &rows);
}

fn show(ctx: &Ctx, client: &Client, at: &VolumeArg, measure: bool) -> Result<()> {
    let volume = if measure {
        ctx.out
            .progress(&format!("Measuring `{}`; this can take long...", at.volume));
        let path = format!("{}?measure=true", at.path());
        send(client, Method::Get, &path, None)
            .and_then(|reply| reply.parse())
            .map_err(|failure| {
                if unclear(&failure) {
                    failure.advised(
                        "Without `--measure` the command shows the last measurement and its time."
                            .to_owned(),
                    )
                } else {
                    failure
                }
            })?
    } else {
        at.read(client)?
    };
    ctx.out.emit(&volume, || print_volume(&at.galaxy, &volume));
    Ok(())
}

// ---- making and changing ----

const NOT_MADE: &str = "The event `volume.create_failed` among the galaxy's events has the \
                        reason. When that is put right, create the volume again; its name is \
                        free when `openseat galaxy volume list` no longer shows it.";

fn not_made(at: &VolumeArg) -> Failure {
    Failure::from(Error::new(
        ErrorCode::VolumeNotFound,
        format!("The volume `{}` could not be made.", at.volume),
    ))
    .advised(NOT_MADE.to_owned())
}

/// Reads a volume that is being made until it is there.
fn wait_made(client: &Client, at: &VolumeArg, mut volume: Volume) -> Result<Volume> {
    let (started, id) = (Instant::now(), volume.id);
    while volume.state == VolumeState::Creating {
        let goes_on = |failure: Failure| {
            failure.advised(format!(
                "The Hub goes on making the volume. {} shows its state; do not create it again \
                 while it is there.",
                at.show()
            ))
        };
        if started.elapsed() > MAKING {
            return Err(goes_on(Failure::unreachable(format!(
                "the volume `{}` is not there after {} minutes",
                at.volume,
                MAKING.as_secs() / 60
            ))));
        }
        std::thread::sleep(Duration::from_millis(500));
        // One that could not be made is removed, and its name is free for
        // another then.
        volume = match at.read_if_there(client).map_err(goes_on)? {
            Some(now) if now.id == id => now,
            _ => return Err(not_made(at)),
        };
    }
    match volume.state {
        VolumeState::Removing => Err(not_made(at)),
        _ => Ok(volume),
    }
}

fn create(
    ctx: &Ctx,
    client: &Client,
    at: &VolumeArg,
    body: &CreateVolume,
    no_wait: bool,
) -> Result<()> {
    let path = volumes_path(&at.galaxy);
    let volume = client
        .send_long(Method::Post, &path, Payload::json(body)?, None, Auth::Token)
        .and_then(|reply| answered(&reply))
        .map_err(|failure| {
            looked_up(client, at, failure, "created", |now| match now {
                Some(volume) if volume.state == VolumeState::Removing => Found::Done(format!(
                    "The volume `{}` was not made. {NOT_MADE}",
                    at.volume
                )),
                Some(volume) => Found::Done(format!(
                    "There is a volume `{}` now, in the state `{}`. Do not create it again; {} \
                     shows how it goes on.",
                    at.volume,
                    word(&volume.state),
                    at.show()
                )),
                None => Found::Open("it was not there".to_owned()),
            })
        })?;
    if volume.state == VolumeState::Creating && !no_wait {
        ctx.out.progress(&format!(
            "Waiting until the storage of `{}` is made...",
            at.volume
        ));
    }
    let volume = if no_wait {
        volume
    } else {
        wait_made(client, at, volume)?
    };
    ctx.out.emit(&volume, || {
        if volume.state == VolumeState::Creating {
            println!(
                "The volume `{}` is being made; {} shows when it is ready.",
                at.volume,
                at.show()
            );
        } else {
            println!("Created the volume `{}`.", at.volume);
        }
        print_volume(&at.galaxy, &volume);
    });
    Ok(())
}

fn resize(ctx: &Ctx, client: &Client, at: &VolumeArg, change: UpdateVolume) -> Result<()> {
    let path = at.path();
    let mut retried = false;
    let volume = loop {
        let current = at.read(client)?;
        if !retried {
            ctx.out
                .progress(&format!("Changing the volume `{}`...", at.volume));
        }
        let sent = client
            .send_long(
                Method::Patch,
                &path,
                Payload::json(&change)?,
                Some(current.revision),
                Auth::Token,
            )
            .and_then(|reply| answered(&reply));
        match sent {
            Err(Failure::Api(e)) if e.code == ErrorCode::ConflictRevision && !retried => {
                eprintln!("It was changed meanwhile; trying once more on its new revision.");
                retried = true;
            }
            Err(failure) => {
                return Err(looked_up(client, at, failure, "changed", |now| match now {
                    Some(v)
                        if change.quota.is_none_or(|quota| v.quota == quota)
                            && change
                                .shared_writers
                                .is_none_or(|on| v.shared_writers == on) =>
                    {
                        Found::Done(format!(
                            "The volume `{}` has what you asked for now: its quota is {} and \
                                 it lets {} write.",
                            at.volume,
                            human_size(v.quota),
                            writers(v)
                        ))
                    }
                    Some(v) => Found::Open(format!(
                        "its quota was {} and it let {} write",
                        human_size(v.quota),
                        writers(v)
                    )),
                    None => Found::Open("it was not there".to_owned()),
                }));
            }
            Ok(volume) => break volume,
        }
    };
    ctx.out.emit(&volume, || print_volume(&at.galaxy, &volume));
    Ok(())
}

// ---- deleting and restoring ----

fn delete(ctx: &Ctx, client: &Client, at: &VolumeArg, yes: bool) -> Result<()> {
    let volume = at.read(client)?;
    let name = &at.volume;
    if matches!(volume.state, VolumeState::Deleting | VolumeState::Removing) {
        return Err(Failure::usage(format!(
            "the volume `{name}` is deleted already; its state is `{}`",
            word(&volume.state)
        )));
    }
    if !volume.mounts.is_empty() {
        let spaces: Vec<_> = volume
            .mounts
            .iter()
            .map(|m| format!("`{}`", m.space))
            .collect();
        return Err(Failure::usage(format!(
            "the volume `{name}` is mounted in {}; nothing was deleted. Take it from each space \
             first, with `openseat galaxy volume unmount {} {name} <SPACE>`",
            spaces.join(", "),
            at.galaxy
        )));
    }
    eprintln!(
        "This deletes the volume `{name}` of the galaxy `{}`{}. No space mounts it.",
        at.galaxy,
        volume.used.map_or_else(String::new, |used| format!(
            ", with {} in it",
            human_size(used)
        ))
    );
    eprintln!(
        "It can be restored for 24 hours, or for as long as the operator has set in \
         `galaxies.volume_hold`: with {}, by an account that holds `server.galaxies.manage`. Then \
         what is in it is removed for good.",
        at.restore()
    );
    confirm("Delete it?", yes, "deleted")?;
    let volume = send(client, Method::Delete, &at.path(), Some(volume.revision))
        .and_then(|reply| answered(&reply))
        .map_err(|failure| {
            looked_up(client, at, failure, "deleted", |now| match now {
                Some(v) if v.state == VolumeState::Deleting => Found::Done(format!(
                    "The volume `{name}` is deleted now, and can still be restored with {}.",
                    at.restore()
                )),
                Some(v) if v.state != VolumeState::Removing => {
                    Found::Open(format!("its state was `{}`", word(&v.state)))
                }
                _ => Found::Done(format!("The volume `{name}` is gone now.")),
            })
        })?;
    ctx.out.emit(&volume, || {
        let until = volume.delete_after.map_or_else(
            || "its data is removed".to_owned(),
            |until| until.to_string(),
        );
        println!(
            "Deleted the volume `{name}`. {} brings it back until {until}.",
            at.restore()
        );
    });
    Ok(())
}

fn restore(ctx: &Ctx, client: &Client, at: &VolumeArg) -> Result<()> {
    let name = &at.volume;
    let volume = client
        .send_long(
            Method::Post,
            &restore_volume_path(&at.galaxy, &at.volume),
            Payload::json(&NoFields {})?,
            None,
            Auth::Token,
        )
        .and_then(|reply| answered(&reply))
        .map_err(|failure| {
            looked_up(client, at, failure, "restored", |now| match now {
                Some(v) if matches!(v.state, VolumeState::Ready | VolumeState::OverQuota) => {
                    Found::Done(format!("The volume `{name}` is restored."))
                }
                Some(v) => Found::Open(format!("its state was `{}`", word(&v.state))),
                None => Found::Open("it was not there".to_owned()),
            })
        })?;
    ctx.out.emit(&volume, || {
        println!("Restored the volume `{name}`.");
        print_volume(&at.galaxy, &volume);
    });
    Ok(())
}

// ---- mounts ----

/// What the volume says of its mount in the space after a failure. `begun`
/// when the Hub had taken the request: then its change failed or was lost.
fn mount_after_failure(
    client: &Client,
    at: &VolumeArg,
    space: &SpaceName,
    failure: Failure,
    begun: bool,
) -> Failure {
    if !begun && !unclear(&failure) {
        return in_its_time(failure);
    }
    // A change that ended with an error is over.
    let over = begun && matches!(failure, Failure::Api(_));
    let look = if over {
        format!("{} lists the mounts.", at.show())
    } else {
        format!(
            "The Hub may still be at it: look with {} before you try again.",
            at.show()
        )
    };
    let name = &at.volume;
    failure.advised(match at.read(client) {
        Ok(volume) => match volume.mounts.iter().find(|m| m.space == *space) {
            Some(mount) => format!(
                "`{space}` mounts the volume `{name}` {}, by now. {look}",
                mounted_at(mount)
            ),
            None => format!("`{space}` does not mount the volume `{name}` now. {look}"),
        },
        Err(_) => format!("It is not known whether `{space}` mounts the volume `{name}`. {look}"),
    })
}

/// Follows what a change of a mount answered: a change while the instances
/// are replaced, or the volume when none had to be.
fn finish_mount(
    ctx: &Ctx,
    client: &Client,
    at: &VolumeArg,
    space: &SpaceName,
    sent: Result<Reply>,
    wait: &WaitArg,
    done: impl Fn(&str) -> String,
) -> Result<()> {
    let told = |begun| move |failure| mount_after_failure(client, at, space, failure, begun);
    let reply = sent.map_err(told(false))?;
    if reply.status != 202 {
        let volume = answered(&reply).map_err(told(false))?;
        ctx.out.emit(&volume, || {
            println!("{}", done("no instance had to be replaced"));
        });
        return Ok(());
    }
    let change: Change = reply.parse().map_err(told(false))?;
    if let Some(note) = &change.note {
        eprintln!("warning: {}", output::clean(note));
    }
    let done = done("the instances were replaced");
    finish_change(ctx, client, change, wait, &done).map_err(told(true))
}

fn replaces(space: &SpaceName) -> String {
    format!("The instances of `{space}` are replaced; a run that is going keeps the mounts it has.")
}

fn mount(
    ctx: &Ctx,
    client: &Client,
    at: &VolumeArg,
    space: &SpaceName,
    body: &PutMount,
    wait: &WaitArg,
) -> Result<()> {
    let name = &at.volume;
    let volume = at.read(client)?;
    let where_to = format!(
        "at `{}`, {}",
        output::clean(&body.path),
        mode(body.read_only)
    );
    eprintln!("This mounts the volume `{name}` in the space `{space}` {where_to}.");
    if let Some(mount) = volume.mounts.iter().find(|m| m.space == *space)
        && (mount.path != body.path || mount.read_only != body.read_only)
    {
        eprintln!(
            "It is mounted there {}; that mount is replaced.",
            mounted_at(mount)
        );
    }
    eprintln!("{}", replaces(space));
    let sent = client.send_long(
        Method::Put,
        &at.mount_path(space),
        Payload::json(body)?,
        None,
        Auth::Token,
    );
    // The variable that the Hub gives the space's programs (GX-64).
    let variable = name.as_str().to_uppercase().replace('-', "_");
    finish_mount(ctx, client, at, space, sent, wait, |instances| {
        format!(
            "Mounted `{name}` in `{space}` {where_to}; {instances}. Its programs find the \
             directory in `OPENSEAT_VOLUME_{variable}`."
        )
    })
}

fn unmount(
    ctx: &Ctx,
    client: &Client,
    at: &VolumeArg,
    space: &SpaceName,
    wait: &WaitArg,
) -> Result<()> {
    let name = &at.volume;
    let volume = at.read(client)?;
    let Some(mount) = volume.mounts.iter().find(|m| m.space == *space) else {
        return Err(Failure::usage(format!(
            "the space `{space}` does not mount the volume `{name}`. {} lists those that do",
            at.show()
        )));
    };
    eprintln!(
        "This takes the volume `{name}`, at `{}`, from the space `{space}`. What is in it stays.",
        output::clean(&mount.path)
    );
    eprintln!("{}", replaces(space));
    let sent = send(client, Method::Delete, &at.mount_path(space), None);
    finish_mount(ctx, client, at, space, sent, wait, |instances| {
        format!("Unmounted `{name}` from `{space}`; {instances}.")
    })
}

/// What a refusal says when the Hub has galaxies and is older than volumes: it
/// answers `request.not_found` at every address of them. A space that is not
/// there has that code too, so the list is asked for first.
fn explain(client: &Client, galaxy: &GalaxyName, failure: Failure) -> Failure {
    let absent = |f: &Failure| matches!(f, Failure::Api(e) if e.code == ErrorCode::RequestNotFound);
    if !absent(&failure) {
        return failure;
    }
    match volumes_of(client, galaxy) {
        Err(Failure::Api(mut body)) if body.code == ErrorCode::RequestNotFound => {
            body.message = "this Hub has no volumes: its release is older than they are, so its \
                            operator has to upgrade it"
                .into();
            body.fault = Fault::Operator;
            Failure::Api(body)
        }
        _ => failure,
    }
}

pub(super) fn run(ctx: &Ctx, client: &Client, command: VolumeCommand) -> Result<()> {
    let galaxy = match &command {
        VolumeCommand::List { galaxy } => galaxy,
        VolumeCommand::Show { at, .. }
        | VolumeCommand::Create { at, .. }
        | VolumeCommand::Resize { at, .. }
        | VolumeCommand::Delete { at, .. }
        | VolumeCommand::Restore(at)
        | VolumeCommand::Mount { at, .. }
        | VolumeCommand::Unmount { at, .. } => &at.galaxy,
    };
    let galaxy = galaxy.clone();
    dispatch(ctx, client, command).map_err(|failure| explain(client, &galaxy, failure))
}

fn dispatch(ctx: &Ctx, client: &Client, command: VolumeCommand) -> Result<()> {
    match command {
        VolumeCommand::List { galaxy } => {
            let volumes: Vec<Volume> = volumes_of(client, &galaxy)?;
            ctx.out.emit(&volumes, || print_volumes(&volumes));
            Ok(())
        }
        VolumeCommand::Show { at, measure } => show(ctx, client, &at, measure),
        VolumeCommand::Create {
            at,
            size,
            kind,
            backend,
            shared_writers,
            no_wait,
        } => {
            let body = CreateVolume {
                name: at.volume.clone(),
                kind,
                backend,
                quota: size,
                shared_writers: shared_writers.unwrap_or(false),
            };
            create(ctx, client, &at, &body, no_wait)
        }
        VolumeCommand::Resize { at, change } => {
            let change = UpdateVolume {
                quota: change.size,
                shared_writers: change.shared_writers,
            };
            resize(ctx, client, &at, change)
        }
        VolumeCommand::Delete { at, yes } => delete(ctx, client, &at, yes),
        VolumeCommand::Restore(at) => restore(ctx, client, &at),
        VolumeCommand::Mount {
            at,
            space,
            path,
            read_only,
            wait,
        } => {
            let chosen = path.is_none();
            let path = path.unwrap_or_else(|| format!("/mnt/{}", at.volume));
            let done = mount(
                ctx,
                client,
                &at,
                &space,
                &PutMount { path, read_only },
                &wait,
            );
            done.map_err(|failure| match failure {
                // The name of the volume is no name for a directory there.
                Failure::Api(e) if chosen && e.code == ErrorCode::VolumePathInvalid => {
                    Failure::Api(e).advised(format!(
                        "No path was given, so it was `/mnt/{0}`. Give another one: `openseat \
                         galaxy volume mount {1} {0} {space} /mnt/<PATH>`.",
                        at.volume, at.galaxy
                    ))
                }
                failure => failure,
            })
        }
        VolumeCommand::Unmount { at, space, wait } => unmount(ctx, client, &at, &space, &wait),
    }
}
