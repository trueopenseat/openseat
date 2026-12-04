//! `openseat params`: the parameters a script or a document declares.

use super::{Ctx, space_name};
use crate::output::{Result, table};
use openseat_types::api::params::{Params, params_path};
use serde_json::Value as Json;

#[derive(clap::Args)]
pub struct ParamsArgs {
    /// The space; by default the one of openseat.toml in this directory.
    #[arg(value_name = "SPACE")]
    space: Option<String>,
}

/// A default or a choice as the project file would hold it: text without
/// quotes, everything else as JSON writes it.
fn shown(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub fn params(ctx: &Ctx, args: ParamsArgs) -> Result<()> {
    let name = space_name(args.space.as_deref())?;
    let client = ctx.client()?;
    let declared: Params = client.get(&params_path(&name))?;
    ctx.out.emit(&declared, || {
        if declared.is_empty() {
            println!(
                "`{name}` declares no parameters. Declare them in `[params]` of openseat.toml."
            );
            return;
        }
        let rows: Vec<_> = declared
            .iter()
            .map(|(param, decl)| {
                vec![
                    param.clone(),
                    decl.kind.clone(),
                    shown(&decl.default),
                    decl.choices
                        .as_ref()
                        .map(|c| c.iter().map(shown).collect::<Vec<_>>().join(", "))
                        .unwrap_or_default(),
                ]
            })
            .collect();
        table(&["NAME", "TYPE", "DEFAULT", "CHOICES"], &rows);
        println!(
            "Give values with `openseat run {name} --param NAME=VALUE`. Values are visible to \
             the space's collaborators; never pass a secret."
        );
    });
    Ok(())
}
