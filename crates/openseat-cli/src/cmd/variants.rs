//! `openseat variants`: the variants of a document, with their addresses
//! and what each shows.

use super::{Ctx, space_name};
use crate::client::Client;
use crate::output::{self, Result, table, word};
use openseat_types::api::variants::{Variant, variants_path};
use openseat_types::id::SpaceName;
use serde_json::Value as Json;

#[derive(clap::Args)]
pub struct VariantsArgs {
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(value_name = "SPACE")]
    space: Option<String>,
    /// Also print each variant's complete values.
    #[arg(long)]
    values: bool,
}

/// What a variant shows: the version and the run that rendered it.
fn shows(variant: &Variant) -> String {
    match &variant.output {
        Some(output) => format!("version {}, run {}", output.version, output.run_id),
        None => "no output yet".to_owned(),
    }
}

fn schedule(variant: &Variant) -> String {
    match &variant.schedule {
        Some(schedule) => {
            let mut text = format!(
                "{} ({})",
                output::clean(&schedule.schedule),
                output::clean(&schedule.timezone)
            );
            if schedule.state != openseat_types::api::schedules::ScheduleState::Active {
                text.push_str(&format!(", {}", word(&schedule.state)));
            }
            text
        }
        None => "-".to_owned(),
    }
}

fn value_text(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub fn variants(ctx: &Ctx, args: VariantsArgs) -> Result<()> {
    let name = space_name(args.space.as_deref())?;
    let client = ctx.client()?;
    let listed: Vec<Variant> = client.get(&variants_path(&name))?;
    ctx.out.emit(&listed, || {
        if listed.is_empty() {
            println!(
                "`{name}` has no variants. Declare them in `[variants.<name>]` of openseat.toml \
                 and deploy."
            );
            return;
        }
        let rows: Vec<_> = listed
            .iter()
            .map(|variant| {
                vec![
                    output::clean(&variant.name),
                    schedule(variant),
                    shows(variant),
                    output::clean(&variant.address),
                ]
            })
            .collect();
        table(&["NAME", "SCHEDULE", "SHOWS", "ADDRESS"], &rows);
        if args.values {
            for variant in &listed {
                for (param, value) in &variant.params {
                    println!(
                        "{}: {}={}",
                        output::clean(&variant.name),
                        output::clean(param),
                        output::clean(&value_text(value))
                    );
                }
            }
        }
        println!(
            "Render one with `openseat run {name} --variant NAME`. A variant's values are \
             visible to everyone who may read the space's settings."
        );
    });
    Ok(())
}

/// Fails unless the Hub knows variants. A Hub older than variants would
/// ignore `?variant=` and show, pause or change the default's schedule or
/// mail instead, so a command asks for the list first.
pub fn hub_knows_variants(client: &Client, space: &SpaceName) -> Result<()> {
    client
        .get::<Vec<Variant>>(&variants_path(space))
        .map(|_| ())
        .map_err(|e| super::integrations::older_hub_for(client, e, "variants"))
}

/// Reads `--variant`: a variant name, refused before any request when it
/// cannot be one. An empty name would mean the default to the Hub.
pub fn parse_variant(text: &str) -> std::result::Result<String, String> {
    match openseat_types::params::VariantName::refused(text) {
        Some(why) => Err(format!("`{}` {why}", output::clean(text))),
        None => Ok(text.to_owned()),
    }
}
