//! What `openseat init` tells the publisher of an Elixir project: how the
//! application listens on the socket the Hub names (EL-12), and where the file
//! of its database goes. The project's
//! files are read as text and never changed; `mix.exs` and the others are
//! programs, and nothing here runs or evaluates them.

use crate::bundle::{IGNORE_FILE, Kind, Tree};
use openseat_types::plan::{ELIXIR_SOCKET_LINES, MIX_LOCKFILE};
use std::path::Path;

const CONFIG: &str = "config/config.exs";
const RUNTIME: &str = "config/runtime.exs";
const RELEASES: &str = "config/releases.exs";

/// A larger file is not read.
const MAX_FILE: u64 = 1024 * 1024;

/// The names in [`ELIXIR_SOCKET_LINES`].
const EXAMPLE_APP: &str = ":hello";
const EXAMPLE_ENDPOINT: &str = "HelloWeb.Endpoint";

/// In place of the lines with which a project that Phoenix generated for SQLite
/// stops when `DATABASE_PATH` is not set.
const DATABASE_LINES: &str = "  database_path =
    System.get_env(\"DATABASE_PATH\") ||
      Path.join(System.fetch_env!(\"OPENSEAT_DATA_DIR\"), \"app.db\")
";

/// The longest name taken from a project.
const MAX_NAME: usize = 100;

/// How much of the text after a `config` is searched for its two names.
const MAX_STATEMENT: usize = 400;

/// What to add to a project, and what to say of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advice {
    /// Where the lines go.
    pub before: String,
    /// The lines, as they are written in the project.
    pub lines: String,
    /// What more there is to know of the lines: whole lines, or empty.
    pub after: String,
}

/// The file with the settings a release reads at each start.
enum Settings {
    /// This file of the bundle.
    Sent(&'static str),
    /// This file is there, and an ignore rule leaves it out.
    LeftOut(&'static str),
    Missing,
}

impl Settings {
    /// As Mix chooses: `config/releases.exs`, the older name, counts only
    /// while there is no `config/runtime.exs`.
    fn of(dir: &Path, tree: &Tree) -> Settings {
        let files = [RUNTIME, RELEASES];
        if let Some(sent) = files.into_iter().find(|name| tree.has(name)) {
            Settings::Sent(sent)
        } else if let Some(name) = files.into_iter().find(|name| dir.join(name).is_file()) {
            Settings::LeftOut(name)
        } else {
            Settings::Missing
        }
    }

    fn text(&self, dir: &Path, tree: &Tree) -> Option<String> {
        match self {
            Settings::Sent(name) => code(tree, name),
            Settings::LeftOut(name) => text_of(&dir.join(name)),
            Settings::Missing => None,
        }
    }

    /// What to say of a file that is left out: a sentence.
    fn left_out(&self) -> Option<String> {
        let Settings::LeftOut(name) = self else {
            return None;
        };
        Some(format!(
            "{name} is left out by an ignore rule, and the application would start without its settings: \
             remove the rule from .gitignore or {IGNORE_FILE}."
        ))
    }
}

/// What to tell a project of the type `elixir`. `None` when its settings read
/// `OPENSEAT_SOCKET` already.
pub fn advice(dir: &Path, tree: &Tree) -> Option<Advice> {
    let settings = Settings::of(dir, tree);
    let text = settings.text(dir, tree);
    let names_socket = |text: &str| text.contains("\"OPENSEAT_SOCKET\"");
    if matches!(settings, Settings::Sent(_)) && text.as_deref().is_some_and(names_socket) {
        return None;
    }
    let in_a_module = tree
        .entries
        .iter()
        .filter(|e| is_own_module(&e.rel))
        .any(|e| code(tree, &e.rel).as_deref().is_some_and(names_socket));
    // Without a lockfile that can be read, Phoenix is the usual case.
    let lock = code(tree, MIX_LOCKFILE);
    let mut advice = match lock {
        Some(lock) if !has_entry(&lock, "phoenix") => for_plug(&lock, &settings),
        _ => for_phoenix(tree, &settings, text.as_deref()),
    };
    if in_a_module {
        advice.before = format!(
            "A module of the project names `OPENSEAT_SOCKET`. If it already listens there, change nothing.\n{}",
            advice.before
        );
    }
    Some(advice)
}

/// What to tell a project with SQLite whose settings read `DATABASE_PATH`,
/// which the Hub does not set. `None` when they name `OPENSEAT_DATA_DIR`.
pub fn database_advice(dir: &Path, tree: &Tree) -> Option<Advice> {
    let settings = Settings::of(dir, tree);
    let text = settings.text(dir, tree)?;
    let lock = code(tree, MIX_LOCKFILE)?;
    if !has_entry(&lock, "ecto_sqlite3")
        || !text.contains("\"DATABASE_PATH\"")
        || text.contains("OPENSEAT_DATA_DIR")
    {
        return None;
    }
    let file = match settings {
        Settings::Sent(name) | Settings::LeftOut(name) => name,
        Settings::Missing => RUNTIME,
    };
    Some(Advice {
        before: format!(
            "The file of the database belongs in the space's data directory, which every version of the \
             space keeps. In {file}, write these lines in place of those that read `DATABASE_PATH` and \
             stop without it:"
        ),
        lines: DATABASE_LINES.to_owned(),
        after: String::new(),
    })
}

fn for_phoenix(tree: &Tree, settings: &Settings, text: Option<&str>) -> Advice {
    let mut lines = ELIXIR_SOCKET_LINES.to_owned();
    // Phoenix writes this for a project, but not for an umbrella project.
    let address = !text.is_some_and(|text| text.contains("\"PHX_HOST\""));
    if address {
        lines = lines.replace(
            "    server: true\n",
            "    url: [host: System.get_env(\"PHX_HOST\"), port: 443, scheme: \"https\"],\n    server: true\n",
        );
    }
    let config = code(tree, CONFIG);
    let mut after = match config.as_deref().and_then(endpoint) {
        Some((app, module)) => {
            lines = lines
                .replace(EXAMPLE_APP, &format!(":{app}"))
                .replace(EXAMPLE_ENDPOINT, module);
            String::new()
        }
        None => format!(
            "`{EXAMPLE_APP}` and `{EXAMPLE_ENDPOINT}` are examples, because {CONFIG} does not show one endpoint: \
             write the names of the project's own application and endpoint.\n"
        ),
    };
    if address {
        after.push_str(
            "LiveView needs the line with `url`: without it, it refuses the visitors' WebSocket.\n",
        );
    }
    let place = match (settings.left_out(), settings) {
        (Some(left_out), _) => {
            format!("{left_out} If the file does not have these lines yet, add them at its end:")
        }
        (None, Settings::Sent(name)) => format!("Add these lines at the end of {name}:"),
        (None, _) => format!(
            "There is no {RUNTIME}: make one that begins with `import Config`, and add these lines:"
        ),
    };
    let before = format!("The application has to listen on the socket the Hub names. {place}");
    Advice {
        before,
        lines,
        after,
    }
}

fn for_plug(lock: &str, settings: &Settings) -> Advice {
    let mut lines = "\
listen =
  case System.get_env(\"OPENSEAT_SOCKET\") do
    nil -> [port: 4000]
    socket -> [ip: {:local, socket}, port: 0]
  end

"
    .to_owned();
    lines.push_str(
        if has_entry(lock, "plug_cowboy") && !has_entry(lock, "bandit") {
            "children = [{Plug.Cowboy, scheme: :http, plug: Hello.Router, options: listen}]\n"
        } else {
            "children = [{Bandit, [plug: Hello.Router] ++ listen}]\n"
        },
    );
    let mut after =
        "`Hello.Router` and the port 4000 are examples: write the project's own plug and port.\n"
            .to_owned();
    if let Some(left_out) = settings.left_out() {
        after.push_str(&format!("{left_out}\n"));
    }
    Advice {
        before: "The application has to listen on the socket the Hub names. The project does not use Phoenix, \
                 so change the code that starts its web server, usually `start/2` of its application, like this:"
            .to_owned(),
        lines,
        after,
    }
}

/// Whether a file is a module of the project itself, and not of a package or
/// of what Mix made.
fn is_own_module(rel: &str) -> bool {
    rel.ends_with(".ex") && !rel.starts_with("deps/") && !rel.starts_with("_build/")
}

/// [`text_of`] a file of the bundle, if it is there and no link.
fn code(tree: &Tree, rel: &str) -> Option<String> {
    let entry = tree.entries.iter().find(|e| e.rel == rel)?;
    match entry.kind {
        Kind::File { .. } => text_of(&entry.path),
        Kind::Link { .. } => None,
    }
}

/// The text of a file without the lines that are comments. `None` when it is
/// a link, is large or is no text.
fn text_of(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let lines = text.lines().filter(|l| !l.trim_start().starts_with('#'));
    Some(lines.collect::<Vec<_>>().join("\n"))
}

/// Whether a `mix.lock` has an entry for the package, by the rule the type
/// `elixir` finds a project with: Mix writes each on a line of its own.
fn has_entry(lock: &str, package: &str) -> bool {
    let key = format!("\"{package}\":");
    lock.lines().any(|line| {
        let line = line.trim_start();
        line.strip_prefix("%{")
            .unwrap_or(line)
            .trim_start()
            .starts_with(&key)
    })
}

/// The application and the endpoint that `config :shop, ShopWeb.Endpoint, …`
/// names. `None` when there is no such line, or when lines name different
/// ones.
fn endpoint(config: &str) -> Option<(&str, &str)> {
    let mut found = None;
    let mut at = 0;
    for line in config.split_inclusive('\n') {
        let start = at + line.len() - line.trim_start().len();
        at += line.len();
        if !line.trim_start().starts_with("config") {
            continue;
        }
        // The names may be on the next lines, and not far away.
        let statement = &config[start..];
        let statement = &statement[..statement.floor_char_boundary(MAX_STATEMENT)];
        let Some(names) = endpoint_of(statement) else {
            continue;
        };
        if found.is_some_and(|earlier| earlier != names) {
            return None;
        }
        found = Some(names);
    }
    found
}

/// The two names at the start of a text, if it is such a statement and each
/// is a plain Elixir name: they are printed, and a person copies them into
/// the project's code.
fn endpoint_of(statement: &str) -> Option<(&str, &str)> {
    let rest = statement.strip_prefix("config")?;
    if !rest.starts_with([' ', '\t', '(']) {
        return None;
    }
    let rest = rest
        .trim_start_matches([' ', '\t', '('])
        .strip_prefix(':')?;
    let (app, rest) = rest.split_once(',')?;
    let (module, _) = rest.split_once(',')?;
    let (app, module) = (app.trim_end(), module.trim());
    let word = |text: &str, first: fn(&char) -> bool| {
        text.chars().next().as_ref().is_some_and(first)
            && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let plain = app.len() <= MAX_NAME
        && module.len() <= MAX_NAME
        && word(app, char::is_ascii_lowercase)
        && module
            .split('.')
            .all(|part| word(part, char::is_ascii_uppercase))
        && module.ends_with("Endpoint");
    plain.then_some((app, module))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_is_found_by_its_plain_names_only() {
        let shop = Some(("shop", "ShopWeb.Endpoint"));
        for (config, names) in [
            ("config :shop, ShopWeb.Endpoint, a: 1", shop),
            ("config(:shop, ShopWeb.Endpoint, a: 1)", shop),
            (
                "\r\n  config  :shop ,\r\n\tShopWeb.Endpoint,\r\n  a: 1",
                shop,
            ),
            // Twice the same is one.
            (
                "config :shop, ShopWeb.Endpoint, a: 1\nconfig :shop, ShopWeb.Endpoint, b: 1",
                shop,
            ),
            ("config :s1_X, Endpoint, a: 1", Some(("s1_X", "Endpoint"))),
            (
                "config :shop, ShopWeb.AdminEndpoint, a: 1",
                Some(("shop", "ShopWeb.AdminEndpoint")),
            ),
            ("", None),
            ("config", None),
            ("config :shop", None),
            ("config :shop, ShopWeb.Endpoint", None),
            ("configs :shop, ShopWeb.Endpoint, a: 1", None),
            ("import_config :shop, ShopWeb.Endpoint, a: 1", None),
            ("config :shop, Shop.Mailer, a: 1", None),
            ("config :shop, ShopWeb.EndpointX, a: 1", None),
            ("config :Shop, ShopWeb.Endpoint, a: 1", None),
            ("config :\"shop\", ShopWeb.Endpoint, a: 1", None),
            ("config :shop, shop.Endpoint, a: 1", None),
            ("config :shop, .Endpoint, a: 1", None),
            ("config :shop, Shop Web.Endpoint, a: 1", None),
            ("config :shop, Shop`Web.Endpoint, a: 1", None),
        ] {
            assert_eq!(endpoint(config), names, "{config:?}");
        }
        let at = |n: usize| format!("config :shop, {}.Endpoint, a: 1", "A".repeat(n));
        assert!(endpoint(&at(MAX_NAME - 9)).is_some());
        assert_eq!(endpoint(&at(MAX_NAME - 8)), None);
    }

    #[test]
    fn an_entry_of_a_lock_begins_its_line() {
        let lock = "%{\n  \"bandit\": {:hex, :bandit, \"1\", [\"plug\": 1]},\n}\n";
        assert!(has_entry(lock, "bandit"));
        assert!(!has_entry(lock, "plug"));
        assert!(has_entry("%{\"plug\": {:hex}}", "plug"));
    }
}
