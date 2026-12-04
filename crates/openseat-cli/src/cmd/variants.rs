//! `openseat variants`: the variants of a document, with their addresses
//! and what each shows.

use super::{Ctx, space_name};
use crate::output::{self, Result, table, word};
use openseat_types::api::variants::{Variant, variants_path};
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
