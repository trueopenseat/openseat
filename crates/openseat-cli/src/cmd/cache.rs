//! `openseat cache`: what the Rust builds of a space keep for later ones.

use super::Ctx;
use super::space::SpaceArg;
use crate::bundle::human_size;
use crate::output::Result;
use openseat_types::api::Method;
use openseat_types::api::caches::{CacheCleared, clear_path};

#[derive(clap::Args)]
pub struct CacheArgs {
    #[command(subcommand)]
    command: CacheCommand,
}

#[derive(clap::Subcommand)]
enum CacheCommand {
    /// Remove what earlier Rust builds of a space compiled, of everybody. The
    /// next build compiles everything again. What serves goes on.
    Clear(ClearArgs),
}

#[derive(clap::Args)]
struct ClearArgs {
    #[command(flatten)]
    space: SpaceArg,
}

pub fn run(ctx: &Ctx, args: CacheArgs) -> Result<()> {
    let CacheCommand::Clear(args) = args.command;
    let name = args.space.name()?;
    let client = ctx.client()?;
    let cleared: CacheCleared = client.call_empty(Method::Post, &clear_path(&name))?;
    ctx.out
        .emit(&cleared, || println!("{}", said(name.as_str(), &cleared)));
    Ok(())
}

fn said(name: &str, cleared: &CacheCleared) -> String {
    let mut text = format!(
        "The cache of `{name}` is cleared ({}).",
        human_size(cleared.freed_bytes)
    );
    if cleared.serving_from_cache {
        text += " The version that serves may have been built with it: deploy again to build it \
                 anew.";
    }
    if cleared.deploying_from_cache {
        text += " A deployment that is under way may have used it too, and goes live when it \
                 succeeds: deploy again after it, or stop it with `openseat deploy --cancel <ID>`.";
    }
    if cleared.serving_from_cache || cleared.deploying_from_cache {
        text += " Rolling back to an earlier version brings back what was built with the cache.";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_clearing_says() {
        let mut cleared = CacheCleared {
            generation: 1,
            freed_bytes: 3 << 20,
            serving_from_cache: false,
            deploying_from_cache: false,
        };
        let text = said("sales", &cleared);
        assert!(
            text.starts_with("The cache of `sales` is cleared ("),
            "{text}"
        );
        assert!(!text.contains("deploy again"), "{text}");
        cleared.serving_from_cache = true;
        let text = said("sales", &cleared);
        assert!(text.contains("deploy again to build it anew"), "{text}");
        assert!(text.contains("Rolling back"), "{text}");
        assert!(!text.contains("under way"), "{text}");
        cleared.serving_from_cache = false;
        cleared.deploying_from_cache = true;
        let text = said("sales", &cleared);
        assert!(text.contains("is under way may have used it"), "{text}");
        assert!(text.contains("Rolling back"), "{text}");
    }
}
