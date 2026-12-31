//! What `openseat init` tells the publisher of an Elixir project: how the
//! application listens on the socket the Hub names (EL-12). The project's
//! files are read as text and never changed; `mix.exs` and the others are
//! programs, and nothing here runs or evaluates them.

use crate::bundle::{Kind, Tree};
use openseat_types::plan::{ELIXIR_SOCKET_LINES, MIX_LOCKFILE};

const CONFIG: &str = "config/config.exs";
const RUNTIME: &str = "config/runtime.exs";

/// A larger file is not read.
const MAX_FILE: u64 = 1024 * 1024;

/// The names in [`ELIXIR_SOCKET_LINES`].
const EXAMPLE_APP: &str = ":hello";
const EXAMPLE_ENDPOINT: &str = "HelloWeb.Endpoint";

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
    /// What has to be changed in the lines, if anything.
    pub after: Option<String>,
}

/// What to tell a project of the type `elixir`. `None` when it names
/// `OPENSEAT_SOCKET` already.
pub fn advice(tree: &Tree) -> Option<Advice> {
    let runtime = code(tree, RUNTIME);
    let names_socket = |text: &str| text.contains("OPENSEAT_SOCKET");
    if runtime.as_deref().is_some_and(names_socket)
        || tree
            .entries
            .iter()
            .filter(|e| is_own_module(&e.rel))
            .any(|e| code(tree, &e.rel).as_deref().is_some_and(names_socket))
    {
        return None;
    }
    // Without a lockfile that can be read, Phoenix is the usual case.
    let lock = code(tree, MIX_LOCKFILE);
    match lock {
        Some(lock) if !has_entry(&lock, "phoenix") => Some(for_plug(&lock)),
        _ => Some(for_phoenix(tree, runtime.as_deref())),
    }
}

fn for_phoenix(tree: &Tree, runtime: Option<&str>) -> Advice {
    let mut lines = ELIXIR_SOCKET_LINES.to_owned();
    // Phoenix writes this for a project, but not for an umbrella project.
    let address = !runtime.is_some_and(|text| text.contains("PHX_HOST"));
    if address {
        lines = lines.replace(
            "    server: true\n",
            "    url: [host: System.get_env(\"PHX_HOST\"), port: 443, scheme: \"https\"],\n    server: true\n",
        );
    }
    let config = code(tree, CONFIG);
    let after = match config.as_deref().and_then(endpoint) {
        Some((app, module)) => {
            lines = lines
                .replace(EXAMPLE_APP, &format!(":{app}"))
                .replace(EXAMPLE_ENDPOINT, module);
            None
        }
        None => Some(format!(
            "`{EXAMPLE_APP}` and `{EXAMPLE_ENDPOINT}` are examples, because {CONFIG} does not show one endpoint: \
             write the names of the project's own application and endpoint."
        )),
    };
    let mut before = if tree.has(RUNTIME) {
        format!(
            "The application has to listen on the socket the Hub names. Add these lines at the end of {RUNTIME}:"
        )
    } else {
        format!(
            "The application has to listen on the socket the Hub names. There is no {RUNTIME} in the bundle: \
             make one that begins with `import Config`, and add these lines:"
        )
    };
    if address {
        before.push_str(
            "\n(The line with `url` is for LiveView, which else refuses the visitors' WebSocket.)",
        );
    }
    Advice {
        before,
        lines,
        after,
    }
}

fn for_plug(lock: &str) -> Advice {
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
    Advice {
        before: "The application has to listen on the socket the Hub names. The project does not use Phoenix, \
                 so change the code that starts its web server, usually `start/2` of its application, like this:"
            .to_owned(),
        lines,
        after: Some(
            "`Hello.Router` and the port 4000 are examples: write the project's own plug and port."
                .to_owned(),
        ),
    }
}

/// Whether a file is a module of the project itself, and not of a package or
/// of what Mix made. Of the `.exs` files only `config/runtime.exs` is read
/// where the application runs.
fn is_own_module(rel: &str) -> bool {
    rel.ends_with(".ex") && !rel.starts_with("deps/") && !rel.starts_with("_build/")
}

/// The text of a file of the bundle without the lines that are comments.
/// `None` when it is not there, is a link, is large or is no text.
fn code(tree: &Tree, rel: &str) -> Option<String> {
    let entry = tree.entries.iter().find(|e| e.rel == rel)?;
    if !matches!(entry.kind, Kind::File { size } if size <= MAX_FILE) {
        return None;
    }
    let text = std::fs::read_to_string(&entry.path).ok()?;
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
        && module.rsplit('.').next() == Some("Endpoint");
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
