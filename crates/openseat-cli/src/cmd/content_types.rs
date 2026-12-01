//! `content-types list`.

use super::Ctx;
use crate::output::{Result, table, word};
use openseat_types::api::content_types::{self, ContentTypeList};

#[derive(clap::Args)]
pub struct ContentTypesArgs {
    #[command(subcommand)]
    command: ContentTypesCommand,
}

#[derive(clap::Subcommand)]
enum ContentTypesCommand {
    /// List the installed types with the settings each reads from `[runtime]`.
    List,
}

pub fn run(ctx: &Ctx, args: ContentTypesArgs) -> Result<()> {
    match args.command {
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
                            settings.join(", "),
                        ]
                    })
                    .collect();
                table(&["NAME", "KIND", "SLOT", "VERSION", "SETTINGS"], &rows);
            });
            Ok(())
        }
    }
}
