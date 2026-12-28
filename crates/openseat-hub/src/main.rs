//! The Hub server binary: `serve`, and the operator's commands.

use clap::{Parser, Subcommand};
use openseat_hub::{
    backend_records, backup, check, config, containers, db_copy, environment, interpreters,
    kubernetes_outside, rotate_keys, startup,
};
use openseat_types::api::Timestamp;
use openseat_types::paths::DEFAULT_CONFIG_FILE;
use std::path::PathBuf;
use std::process::ExitCode;

/// The Open Seat Hub server.
#[derive(Parser)]
#[command(name = "openseat-hub", version = openseat_types::VERSION, about, max_term_width = 100)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args)]
struct ConfigArg {
    /// The configuration file.
    #[arg(long, value_name = "FILE", default_value = DEFAULT_CONFIG_FILE)]
    config: PathBuf,
}

#[derive(clap::Args)]
struct RotateArgs {
    #[command(flatten)]
    config: ConfigArg,
    /// Rotate the authority of the agents: step 1 makes and keeps the new
    /// one, step 2 signs with it, step 3 drops the old one.
    #[arg(long, value_name = "STEP", value_parser = clap::value_parser!(u8).range(1..=3))]
    agent_authority: Option<u8>,
    /// Restart the instances that have not confirmed, which ends their
    /// sessions (the kubernetes kind).
    #[arg(long)]
    replace: bool,
    /// End the exchanges that a dropped authority's connections still
    /// carry.
    #[arg(long)]
    now: bool,
    /// The old authority's key is stolen: the three steps at once, with
    /// `--replace` and `--now`.
    #[arg(long, conflicts_with = "agent_authority")]
    compromised: bool,
    /// With `--agent-authority 2` and a relay in the way: go on though the
    /// relay does not list the new authority. What the relay lists is its
    /// own word, so the check only saves a Hub that could reach no agent.
    #[arg(long)]
    force: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve(ConfigArg),
    /// Validate the configuration and test the host, without starting.
    Check {
        #[command(flatten)]
        config: ConfigArg,
        /// Probe every protection again, also where the Hub's record of
        /// the last probe holds for this Hub and runtime.
        #[arg(long)]
        again: bool,
        /// Instead, say in advance what this binary would do on the
        /// installation as it is: whether it could join the cluster given
        /// the members' release serials, whether the database holds
        /// migrations it does not know or that are too new, and which
        /// migrations it would apply. Nothing is changed.
        #[arg(long, conflicts_with = "again")]
        upgrade: bool,
    },
    /// Create the first administrator and print its one-time password.
    InitAdmin {
        #[command(flatten)]
        config: ConfigArg,
        /// The administrator's user name.
        #[arg(long, default_value = "admin")]
        username: String,
        #[arg(long)]
        email: Option<String>,
    },
    /// Find installed Python and R and print them as configuration. With
    /// `--image`, look inside an image of the `podman` backend instead.
    DetectInterpreters {
        /// The `[[images]]` entry to look inside, by name: a container of
        /// the Hub tries the usual paths in it. Nothing is pulled.
        #[arg(long, value_name = "NAME")]
        image: Option<String>,
        #[command(flatten)]
        config: ConfigArg,
    },
    /// Write a consistent copy of the database and the keys into DIR.
    Backup {
        #[command(flatten)]
        config: ConfigArg,
        /// An empty or absent directory.
        dir: PathBuf,
    },
    /// Add a secret-encryption key and seal every stored secret value
    /// again under it. With `--agent-authority STEP` or `--compromised`,
    /// rotate the authority of the agents instead (three steps). Run while
    /// the Hub is stopped.
    RotateKeys(RotateArgs),
    /// Change what the database records of a backend. Run while the Hub
    /// is stopped.
    Backend {
        #[command(subcommand)]
        command: BackendCommand,
    },
    /// Move the database. Run while the Hub is stopped.
    Db {
        #[command(subcommand)]
        command: DbCommand,
    },
    /// Print the scripts that set a host up for the `podman` backend. The
    /// Hub never runs them: root reads and runs them.
    Containers {
        #[command(subcommand)]
        command: ContainersCommand,
    },
    /// Print what the chart's content-only install needs from this Hub, for
    /// a Hub that runs outside the cluster. Nothing is changed.
    Kubernetes {
        #[command(subcommand)]
        command: KubernetesCommand,
    },
    /// Evaluate one content type definition from standard input. The Hub
    /// runs this itself, as a child process, for a check.
    #[command(name = openseat_hub::eval_child::COMMAND, hide = true)]
    EvalDefinition {
        /// Only try whether this process may lower its resource limits.
        #[arg(long)]
        probe: bool,
    },
}

#[derive(Subcommand)]
enum BackendCommand {
    /// Open a backend that the database records as closed or stopped: the
    /// way out when the default backend is closed and the Hub refuses to
    /// start.
    Open {
        #[command(flatten)]
        config: ConfigArg,
        /// The backend's name in `[[backends]]`.
        name: String,
    },
    /// Put every space deployed before the upgrade to stage 4 on this
    /// backend. Only before the first start after the upgrade.
    Assign {
        #[command(flatten)]
        config: ConfigArg,
        /// The backend's name in `[[backends]]`.
        name: String,
    },
    /// Say what the pods are that carry this installation's labels and
    /// have no row in the database, for a backend whose instances are
    /// pods: after a restored or copied database the Hub deletes none of
    /// them until this is run. Run it while the Hub is stopped: first
    /// with `--list`, then with `--stop-unknown` or `--leave-unknown`,
    /// which turn the sweep of such pods on for the next start.
    Sweep {
        #[command(flatten)]
        config: ConfigArg,
        /// The backend's name in `[[backends]]`.
        name: String,
        /// Show the pods that have no row, each with its age and its
        /// labels, and change nothing.
        #[arg(
            long,
            conflicts_with_all = ["stop_unknown", "leave_unknown"],
            required_unless_present_any = ["stop_unknown", "leave_unknown"]
        )]
        list: bool,
        /// Delete the pods that have no row, naming each.
        #[arg(long, conflicts_with = "leave_unknown")]
        stop_unknown: bool,
        /// Leave them running; the Hub never deletes them for having no
        /// row.
        #[arg(long)]
        leave_unknown: bool,
    },
}

#[derive(Subcommand)]
enum DbCommand {
    /// Copy the installation's SQLite database into the PostgreSQL
    /// database of another configuration, and bar the SQLite database
    /// from then on (`database_moved` in its data directory).
    Copy {
        /// The configuration of the installation as it is: its database is
        /// the SQLite file in its data directory.
        #[command(flatten)]
        config: ConfigArg,
        /// The configuration with `[database] kind = "postgres"` that the
        /// Hub uses from now on.
        #[arg(long, value_name = "FILE")]
        to: PathBuf,
    },
}

/// `--route`: the two routes, and nothing else is taken.
#[derive(Clone, Copy, clap::ValueEnum)]
enum RouteArg {
    Direct,
    Relay,
}

#[derive(Subcommand)]
enum KubernetesCommand {
    /// The values of the chart `openseat-hub` for a Hub outside the cluster
    /// (`outside.enabled`, `outside.route: direct` or `relay`), from the `kubernetes`
    /// entry of this configuration and the addresses the pods see the Hub
    /// at, as a values file for `helm -f`.
    OutsideValues {
        #[command(flatten)]
        config: ConfigArg,
        /// The `kubernetes` entry, by name: needed when the configuration
        /// has more than one.
        #[arg(long, value_name = "NAME")]
        backend: Option<String>,
        /// An address of the Hub's host as the cluster's pods see it (the
        /// source of its connections to them), or a CIDR of such
        /// addresses: the agent's port admits it and open pods cannot
        /// reach it. Repeat it, or separate several with commas.
        #[arg(
            long = "hub-address",
            value_name = "ADDRESS",
            required = true,
            value_delimiter = ','
        )]
        hub_address: Vec<String>,
        /// The route of the values: `relay` (the default of an entry
        /// outside) or `direct`, in place of the entry's own `agent_route`.
        #[arg(long, value_name = "ROUTE", value_enum)]
        route: Option<RouteArg>,
        /// With the relay route: a range of the cluster's pods (a
        /// CIDR or an address). The relay opens connections only to
        /// these. Repeat it, or separate several with commas.
        #[arg(long = "pod-range", value_name = "CIDR", value_delimiter = ',')]
        pod_range: Vec<String>,
        /// With `agent_route = "relay"`: a range of the cluster's
        /// services, which the relay refuses to open.
        #[arg(long = "service-range", value_name = "CIDR", value_delimiter = ',')]
        service_range: Vec<String>,
        /// With `agent_route = "relay"`: a range of the cluster's nodes,
        /// which the relay refuses to open.
        #[arg(long = "node-range", value_name = "CIDR", value_delimiter = ',')]
        node_range: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ContainersCommand {
    /// The set-up of the host for the `podman` backend, as a script for root.
    Setup {
        #[command(flatten)]
        config: ConfigArg,
        /// Print the script. Required: the Hub does not change the host.
        #[arg(long)]
        print: bool,
        /// The undo of the set-up instead.
        #[arg(long, conflicts_with = "network_rules")]
        undo: bool,
        /// Only the address rules, for this host's addresses of the moment.
        #[arg(long)]
        network_rules: bool,
        /// The `podman` entry to set up, by name: needed when the
        /// configuration has more than one.
        #[arg(long, value_name = "NAME")]
        backend: Option<String>,
    },
    /// The command that repairs Podman's state after the runtime user's
    /// manager restarted, for root to run.
    Recover {
        #[command(flatten)]
        config: ConfigArg,
        /// Print the command. Required: the Hub does not run it.
        #[arg(long)]
        print: bool,
        /// The `podman` entry, by name: needed when the configuration has
        /// more than one.
        #[arg(long, value_name = "NAME")]
        backend: Option<String>,
    },
    /// Whether the runtime root is the set-up's bounded tmpfs, as the Hub
    /// will check it (C115(2)). For the research run.
    #[command(hide = true)]
    CheckRunRoot,
}

/// Reads the configuration of a command that opens the database, and
/// makes the checks of [`environment::before_opening`] first: on
/// PostgreSQL, no `PG*` variable and usable files.
fn load_to_open(config: &ConfigArg) -> Result<openseat_types::config::HubConfig, String> {
    let config = config::load(&config.config)?;
    environment::before_opening(&config)?;
    Ok(config)
}

async fn init_admin(config: ConfigArg, username: &str, email: Option<&str>) -> Result<(), String> {
    let config = load_to_open(&config)?;
    // The database belongs to one process. A running Hub holds it, and
    // this refuses at once (C44).
    let app = startup::build_for_command(config).await.map_err(|e| {
        format!(
            "{e}\nRun `init-admin` while the Hub service is stopped on every node of this \
             database, then start the Hubs."
        )
    })?;
    let made = app.auth.init_admin(username, email).await;
    app.events.flush().await;
    app.holding.release(false).await;
    app.store.close().await;
    let made = made.map_err(|e| e.message)?;
    eprintln!(
        "Administrator `{}` created. Sign in with `openseat login --admin` and this one-time \
         password, which is shown only now and is valid until {}:",
        made.user.name,
        Timestamp::from_millis(made.expires_at)
    );
    println!("{}", made.password);
    Ok(())
}

async fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Command::Serve(config) => {
            load_to_open(&config)?;
            startup::serve(&config.config).await?;
        }
        Command::Check {
            config,
            upgrade: true,
            ..
        } => {
            let (text, ok) = openseat_hub::upgrade_check::run(&config.config).await;
            print!("{text}");
            if !ok {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Check { config, again, .. } => {
            // A configuration that cannot be read is `check`'s to report.
            if let Ok(loaded) = config::load(&config.config)
                && let Some(refusal) = check::root_refusal(
                    &loaded,
                    &config.config,
                    rustix::process::geteuid().is_root(),
                )
            {
                eprint!("{refusal}");
                return Ok(ExitCode::FAILURE);
            }
            if let Ok(loaded) = config::load(&config.config)
                && let Err(problem) = environment::before_opening(&loaded)
            {
                print!("database: REFUSED\n  {problem}\n");
                return Ok(ExitCode::FAILURE);
            }
            let (text, ok) = check::run_again(&config.config, again).await;
            print!("{text}");
            if !ok {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::InitAdmin {
            config,
            username,
            email,
        } => init_admin(config, &username, email.as_deref()).await?,
        Command::DetectInterpreters { image, config } => match image {
            None => print!("{}", interpreters::run_command()),
            Some(name) => print!("{}", interpreters::in_image(&config.config, &name).await?),
        },
        Command::Backup { config, dir } => {
            let config = load_to_open(&config)?;
            print!("{}", backup::run(&config, &dir).await?);
        }
        Command::RotateKeys(args) => {
            let config = load_to_open(&args.config)?;
            if args.agent_authority.is_some() || args.compromised {
                print!(
                    "{}",
                    rotate_keys::run_authority(
                        &config,
                        rotate_keys::AuthorityArgs {
                            step: args.agent_authority,
                            replace: args.replace,
                            now: args.now,
                            compromised: args.compromised,
                            force: args.force,
                        },
                    )
                    .await?
                );
            } else if args.replace || args.now || args.force {
                return Err(
                    "--replace, --now and --force go with --agent-authority STEP or --compromised"
                        .into(),
                );
            } else {
                print!("{}", rotate_keys::run(&config).await?);
            }
        }
        Command::Backend {
            command: BackendCommand::Open { config, name },
        } => {
            let config = load_to_open(&config)?;
            print!("{}", backend_records::open_offline(&config, &name).await?);
        }
        Command::Backend {
            command: BackendCommand::Assign { config, name },
        } => {
            let config = load_to_open(&config)?;
            print!("{}", backend_records::assign_offline(&config, &name).await?);
        }
        Command::Backend {
            command:
                BackendCommand::Sweep {
                    config,
                    name,
                    list,
                    stop_unknown,
                    leave_unknown: _,
                },
        } => {
            let config = load_to_open(&config)?;
            let unknown = if list {
                openseat_hub::remote_sweep::Unknown::List
            } else if stop_unknown {
                openseat_hub::remote_sweep::Unknown::Stop
            } else {
                openseat_hub::remote_sweep::Unknown::Leave
            };
            print!(
                "{}",
                openseat_hub::remote_sweep::sweep_offline(&config, &name, unknown).await?
            );
        }
        Command::Db {
            command: DbCommand::Copy { config, to },
        } => {
            let from = load_to_open(&config)?;
            let to = load_to_open(&ConfigArg { config: to })?;
            print!("{}", db_copy::run(&from, &to).await?);
        }
        Command::Containers {
            command:
                ContainersCommand::Setup {
                    config,
                    print,
                    undo,
                    network_rules,
                    backend,
                },
        } => {
            if !print {
                return Err(containers::NOT_RUN.to_owned());
            }
            let script = if undo {
                containers::Script::Undo
            } else if network_rules {
                containers::Script::NetworkRules
            } else {
                containers::Script::Setup
            };
            print!(
                "{}",
                containers::print_setup(&config.config, script, backend.as_deref())?
            );
        }
        Command::Containers {
            command:
                ContainersCommand::Recover {
                    config,
                    print,
                    backend,
                },
        } => {
            if !print {
                return Err(containers::RECOVER_NOT_RUN.to_owned());
            }
            print!(
                "{}",
                containers::print_recover(&config.config, backend.as_deref())?
            );
        }
        Command::Containers {
            command: ContainersCommand::CheckRunRoot,
        } => print!("{}", containers::check_run_root_now()?),
        Command::Kubernetes {
            command:
                KubernetesCommand::OutsideValues {
                    config,
                    backend,
                    hub_address,
                    route,
                    pod_range,
                    service_range,
                    node_range,
                },
        } => print!(
            "{}",
            kubernetes_outside::print_outside_values(
                &config.config,
                backend.as_deref(),
                &hub_address,
                kubernetes_outside::RelayFacts {
                    route: route.map(|r| match r {
                        RouteArg::Direct => openseat_types::config::AgentRoute::Direct,
                        RouteArg::Relay => openseat_types::config::AgentRoute::Relay,
                    }),
                    pod_ranges: pod_range,
                    service_ranges: service_range,
                    node_ranges: node_range,
                    ..Default::default()
                },
            )
            .await?
        ),
        // Handled in `main`, before any thread is started.
        Command::EvalDefinition { probe } => return Ok(openseat_hub::eval_child::run(probe)),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // The child of a check needs no runtime, and must have no thread of
    // its own before it lowers its limits.
    if let Command::EvalDefinition { probe } = cli.command {
        return openseat_hub::eval_child::run(probe);
    }
    // A panic of the SAML library prints a fixed line, not the response.
    openseat_auth::saml::install_panic_hook();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("openseat-hub: cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(problem) => {
            eprintln!("openseat-hub: {problem}");
            // A Hub that left because another holds its database leaves
            // at once (C56): what still runs in the background is not
            // waited for long.
            runtime.shutdown_timeout(std::time::Duration::from_secs(2));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
