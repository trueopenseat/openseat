//! `content-types list`, and the operator's `content-types check` and
//! `content-types reload`.

use super::Ctx;
use crate::bundle;
use crate::output::{self, EXIT_FAILED, Failure, Result, table, word};
use openseat_types::api::Method;
use openseat_types::api::content_types::{
    self, CheckRequest, CheckResult, ContentTypeList, MAX_DEFINITION_BYTES, ReloadOutcome,
    ReloadResponse, TypeOrigin,
};
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct ContentTypesArgs {
    #[command(subcommand)]
    command: ContentTypesCommand,
}

#[derive(clap::Subcommand)]
enum ContentTypesCommand {
    /// List the installed types with the settings each reads from `[runtime]`.
    List,
    /// Check a definition on the server before installing it. Nothing is
    /// installed. Needs the `admin` role.
    Check {
        /// The definition, a `.star` file.
        file: PathBuf,
        /// A project directory to try the definition on: prints what
        /// `detect` answers and the plan `plan` returns for it.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
    },
    /// Load the operator's definitions again, without a restart. Running
    /// spaces are not touched. Needs the `admin` role. In a cluster the
    /// definitions are the same on every node: a reload is refused where no
    /// other active node has the same files, unless `--first` is given on
    /// the first node of a change.
    Reload {
        /// The first node of a rolling change of the definitions: go on
        /// although no other node has these files yet. Recorded as the
        /// event `content_types.reload_first`.
        #[arg(long)]
        first: bool,
    },
}

fn check(ctx: &Ctx, file: &std::path::Path, project: Option<&std::path::Path>) -> Result<()> {
    let shown = file.display();
    let bytes = std::fs::read(file)
        .map_err(|e| Failure::usage(format!("cannot read the definition {shown}: {e}")))?;
    if bytes.len() > MAX_DEFINITION_BYTES {
        return Err(Failure::usage(format!(
            "{shown} is larger than {} KiB, the most a definition may have",
            MAX_DEFINITION_BYTES / 1024
        )));
    }
    let source = String::from_utf8(bytes)
        .map_err(|_| Failure::usage(format!("{shown} is not UTF-8 text")))?;
    let project = match project {
        Some(dir) => Some(super::init::detect_request(&bundle::walk(dir)?)),
        None => None,
    };
    let request = CheckRequest {
        source,
        file: file
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned),
        project,
    };
    let result: CheckResult =
        ctx.client()?
            .call(Method::Post, content_types::CHECK.path, &request, None)?;
    let failed = !result.errors.is_empty();
    ctx.out.emit(&result, || {
        for error in &result.errors {
            match error.line {
                Some(line) => println!("{shown}:{line}: {}", output::clean(&error.message)),
                None => println!("{shown}: {}", output::clean(&error.message)),
            }
        }
        if let Some(declared) = &result.declaration {
            println!(
                "type:     {} ({}, definition {}, api_version {})",
                output::clean(&declared.name),
                word(&declared.kind),
                output::clean(&declared.definition_version),
                declared.api_version
            );
            if let Some(unit) = &declared.slot_unit {
                println!("slot:     {}", word(unit));
            }
            for (name, setting) in &declared.settings {
                println!(
                    "setting:  {name} ({}{})",
                    word(&setting.setting_type),
                    setting
                        .default
                        .as_ref()
                        .map(|d| format!(", default {}", output::clean(d)))
                        .unwrap_or_default()
                );
            }
            for part in &declared.unstable {
                println!(
                    "notice:   uses `{}`, an unstable part of the interface that may change \
                     in a later release",
                    output::clean(part)
                );
            }
        }
        if request.project.is_some() {
            match &result.matched {
                Some(matched) => println!(
                    "detect:   fits the project: {} (priority {})",
                    output::clean(&matched.reason),
                    matched.priority
                ),
                None => println!(
                    "detect:   does not fit the project; `openseat init` would not offer the type"
                ),
            }
        }
        if let Some(plan) = &result.plan {
            println!("plan:");
            println!("{}", serde_json::to_string_pretty(plan).unwrap_or_default());
        }
        if !failed {
            println!("{shown}: no errors. Nothing was installed.");
        }
    });
    if failed {
        return Err(Failure::RunEnded {
            code: EXIT_FAILED,
            message: format!("{shown} has errors"),
        });
    }
    Ok(())
}

fn reload(ctx: &Ctx, first: bool) -> Result<()> {
    let path = if first {
        format!("{}?first=true", content_types::RELOAD.path)
    } else {
        content_types::RELOAD.path.to_owned()
    };
    let response: ReloadResponse = ctx.client()?.call_empty(Method::Post, &path)?;
    let skipped = response
        .items
        .iter()
        .filter(|item| item.result == ReloadOutcome::Skipped)
        .count();
    ctx.out.emit(&response, || {
        if response.items.is_empty() {
            println!("The server's directory of content types holds no definitions.");
        }
        for item in &response.items {
            let name = item
                .content_type
                .as_ref()
                .map(|t| format!(" ({})", output::clean(t)))
                .unwrap_or_default();
            println!(
                "{}: {}{name}",
                output::clean(&item.file),
                word(&item.result)
            );
            if let Some(error) = &item.error {
                match item.line {
                    Some(line) => println!("  line {line}: {}", output::clean(error)),
                    None => println!("  {}", output::clean(error)),
                }
                if item.content_type.is_some() {
                    println!("  The definition loaded before stays in use.");
                }
            }
            for notice in &item.notices {
                println!("  notice: {}", output::clean(notice));
            }
        }
    });
    if skipped > 0 {
        return Err(Failure::RunEnded {
            code: EXIT_FAILED,
            message: format!("{skipped} of the definitions could not be loaded"),
        });
    }
    Ok(())
}

pub fn run(ctx: &Ctx, args: ContentTypesArgs) -> Result<()> {
    match args.command {
        ContentTypesCommand::Check { file, project } => check(ctx, &file, project.as_deref()),
        ContentTypesCommand::Reload { first } => reload(ctx, first),
        ContentTypesCommand::List => {
            let list: ContentTypeList = ctx.client()?.get(content_types::LIST.path)?;
            ctx.out.emit(&list, || {
                let rows: Vec<_> = list
                    .items
                    .iter()
                    .map(|t| {
                        let settings: Vec<String> = t
                            .settings
                            .iter()
                            .map(|(name, s)| match &s.default {
                                Some(default) => format!("{name}={default}"),
                                None => name.clone(),
                            })
                            .collect();
                        vec![
                            t.name.clone(),
                            word(&t.kind),
                            word(&t.slot_unit),
                            t.definition_version.clone(),
                            word(&t.origin),
                            settings.join(", "),
                        ]
                    })
                    .collect();
                table(
                    &["NAME", "KIND", "SLOT", "VERSION", "ORIGIN", "SETTINGS"],
                    &rows,
                );
                for t in list
                    .items
                    .iter()
                    .filter(|t| t.origin == TypeOrigin::Operator)
                {
                    if let Some(error) = &t.load_error {
                        println!(
                            "\n{}: its file `{}` could not be loaded at the last reload, and \
                             the definition loaded before is in use: {}",
                            output::clean(&t.name),
                            output::clean(t.file.as_deref().unwrap_or_default()),
                            output::clean(error)
                        );
                    }
                    for part in &t.unstable {
                        println!(
                            "\n{}: uses `{}`, an unstable part of the interface that may \
                             change in a later release",
                            output::clean(&t.name),
                            output::clean(part)
                        );
                    }
                }
                for skipped in &list.skipped {
                    println!(
                        "\nskipped `{}`: {}",
                        output::clean(&skipped.file),
                        output::clean(&skipped.error)
                    );
                }
            });
            Ok(())
        }
    }
}
