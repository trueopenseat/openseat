//! The `[dashboard]` table: the address the dashboard is served on.
//!
//! The dashboard is a web application on an origin of its own, beside the
//! Hub's origin and not under the domain spaces are served under. It is
//! off unless `enabled` is true and `host` names it.

use crate::api::meta::ContentMode;
use crate::config::HubConfig;
use crate::domain::is_under;
use serde::{Deserialize, Serialize};

/// The `[dashboard]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DashboardConfig {
    /// Whether the Hub serves the dashboard. Off by default.
    pub enabled: bool,
    /// The dashboard's host name. Required when `enabled` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

fn is_host_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

impl DashboardConfig {
    /// Whether the table is as an absent one.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The host the dashboard is served on: `Some` only when it is on.
    pub fn served_host(&self) -> Option<&str> {
        self.host.as_deref().filter(|_| self.enabled)
    }

    /// The rules that need the configuration alone. The error is the key
    /// and what to change. A name that an existing space or custom domain
    /// already has is refused at start, which reads the database.
    pub fn check(&self, config: &HubConfig) -> Result<(), (&'static str, String)> {
        let Some(host) = self.host.as_deref() else {
            return if self.enabled {
                Err((
                    "dashboard.host",
                    "is required when dashboard.enabled is true; give the dashboard a host name of its own, for example \"dashboard.example.com\"".to_owned(),
                ))
            } else {
                Ok(())
            };
        };
        if !is_host_name(host) {
            return Err((
                "dashboard.host",
                "must be a host name in lower case, without a scheme, port or path".to_owned(),
            ));
        }
        if host == config.server.hub_host {
            return Err((
                "dashboard.host",
                "must differ from server.hub_host: the dashboard is an origin of its own"
                    .to_owned(),
            ));
        }
        let (key, content) = match config.content.mode {
            ContentMode::Subdomain => ("content.domain", config.content.domain.as_deref()),
            ContentMode::Host => ("content.host", config.content.host.as_deref()),
            ContentMode::SameOrigin => ("content.mode", None),
        };
        if let Some(content) = content
            && (host == content || is_under(host, content))
        {
            return Err((
                "dashboard.host",
                format!(
                    "is {key} `{content}` or a name under it; spaces are served there. Give the dashboard a name beside the Hub's, for example \"dashboard.example.com\""
                ),
            ));
        }
        if self.enabled && config.content.mode == ContentMode::SameOrigin {
            return Err((
                "dashboard.enabled",
                "cannot be used with content.mode = \"same-origin\": spaces share the Hub's host there, and the dashboard's own origin would protect nothing".to_owned(),
            ));
        }
        Ok(())
    }

    /// Whether the dashboard is on under a name of the example configuration
    /// that nobody changed: `host` is under `example.com` and the Hub's own
    /// name is not. Nobody is sent there (FE-37).
    pub fn is_left_from_example(&self, config: &HubConfig) -> bool {
        self.served_host()
            .is_some_and(|host| is_under(host, "example.com"))
            && !is_under(&config.server.hub_host, "example.com")
    }

    /// What an operator is warned of at start.
    pub fn warnings(&self, config: &HubConfig) -> Vec<String> {
        let mut warnings = Vec::new();
        let hub = config.server.hub_host.as_str();
        if let Some(host) = self.served_host() {
            // `dashboard.<hub host>` is the name a new installation is given.
            // The cookies of both are `__Host-` cookies, which no name above
            // them can set or read, so the pair is safe, unless cookies are
            // set over plain HTTP (they then have no such prefix).
            let chosen =
                host == format!("dashboard.{hub}") && !config.server.allow_insecure_cookies;
            if is_under(host, hub) && !chosen {
                warnings.push(format!(
                    "dashboard.host `{host}` is a name under server.hub_host `{hub}`. The Hub's own host is then a parent of the dashboard's name; use a name beside the Hub's, for example \"dashboard.example.com\"."
                ));
            }
            if self.is_left_from_example(config) {
                warnings.push(format!(
                    "dashboard.host is still the example's name. Give the dashboard a name of its own, for example `dashboard.{hub}`, or set dashboard.enabled = false."
                ));
            }
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "[server]\nhub_host = \"hub.example.com\"\n\
        [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\
        [[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n";

    fn parse(extra: &str) -> Result<HubConfig, String> {
        HubConfig::parse(&format!("{BASE}{extra}")).map_err(|e| e.message)
    }

    fn refused(extra: &str, key: &str, part: &str) {
        let message = parse(extra).expect_err("refused");
        assert!(
            message.contains(key) && message.contains(part),
            "expected `{key}` and `{part}` in: {message}"
        );
    }

    #[test]
    fn the_dashboard_is_off_without_the_table_and_the_table_is_not_written_back() {
        let config = parse("").unwrap();
        assert!(config.dashboard.is_default());
        assert_eq!(config.dashboard.served_host(), None);
        assert!(!toml::to_string(&config).unwrap().contains("dashboard"));
    }

    #[test]
    fn a_host_beside_the_hub_turns_the_dashboard_on() {
        let on = "[dashboard]\nenabled = true\nhost = \"dashboard.example.com\"\n";
        let config = parse(on).unwrap();
        assert_eq!(
            config.dashboard.served_host(),
            Some("dashboard.example.com")
        );
        assert_eq!(
            HubConfig::parse(&toml::to_string(&config).unwrap()),
            Ok(config)
        );
        // A host without `enabled` is accepted and serves nothing.
        let off = parse("[dashboard]\nhost = \"dashboard.example.com\"\n").unwrap();
        assert_eq!(off.dashboard.served_host(), None);
    }

    #[test]
    fn each_clash_of_the_name_is_refused() {
        refused(
            "[dashboard]\nenabled = true\n",
            "dashboard.host",
            "is required",
        );
        refused(
            "[dashboard]\nhost = \"hub.example.com\"\n",
            "dashboard.host",
            "must differ from server.hub_host",
        );
        refused(
            "[dashboard]\nhost = \"Dash.example.com\"\n",
            "dashboard.host",
            "host name",
        );
        refused(
            "[dashboard]\nhost = \"example-apps.com\"\n",
            "dashboard.host",
            "content.domain",
        );
        refused(
            "[dashboard]\nhost = \"dash.example-apps.com\"\n",
            "dashboard.host",
            "or a name under it",
        );
        let host_mode = BASE.replace(
            "mode = \"subdomain\"\ndomain = \"example-apps.com\"",
            "mode = \"host\"\nhost = \"apps.example.net\"",
        );
        for name in ["apps.example.net", "dash.apps.example.net"] {
            let text = format!("{host_mode}[dashboard]\nhost = \"{name}\"\n");
            let message = HubConfig::parse(&text).expect_err("refused").message;
            assert!(
                message.contains("dashboard.host") && message.contains("content.host"),
                "{message}"
            );
        }
        let same_origin = BASE.replace(
            "mode = \"subdomain\"\ndomain = \"example-apps.com\"",
            "mode = \"same-origin\"\nallow_insecure_same_origin = true",
        );
        let text =
            format!("{same_origin}[dashboard]\nenabled = true\nhost = \"dash.example.com\"\n");
        let message = HubConfig::parse(&text).expect_err("refused").message;
        assert!(
            message.contains("dashboard.enabled") && message.contains("same-origin"),
            "{message}"
        );
    }

    #[test]
    fn a_name_under_the_hub_host_is_warned_of() {
        let config =
            parse("[dashboard]\nenabled = true\nhost = \"dash.hub.example.com\"\n").unwrap();
        assert!(
            config
                .warnings()
                .iter()
                .any(|w| w.contains("dashboard.host") && w.contains("under server.hub_host")),
            "{:?}",
            config.warnings()
        );
        let beside =
            parse("[dashboard]\nenabled = true\nhost = \"dashboard.example.com\"\n").unwrap();
        assert!(
            !beside
                .warnings()
                .iter()
                .any(|w| w.contains("dashboard.host"))
        );
    }

    /// The configuration written for a new installation turns the dashboard on
    /// beside a name of the Hub (FE-37).
    #[test]
    fn the_example_configuration_turns_the_dashboard_on_beside_a_name_of_the_hub() {
        let config = HubConfig::parse(crate::config::EXAMPLE).expect("the example parses");
        assert!(config.dashboard.enabled);
        assert_eq!(
            config.dashboard.served_host(),
            Some(format!("dashboard.{}", config.server.hub_host).as_str())
        );
        assert!(
            !config.warnings().iter().any(|w| w.contains("dashboard.")),
            "{:?}",
            config.warnings()
        );
    }

    #[test]
    fn the_name_dashboard_under_the_hub_is_warned_of_over_plain_http_only() {
        let on = |name: &str| format!("[dashboard]\nenabled = true\nhost = \"{name}\"\n");
        let warned = |config: &HubConfig| {
            config
                .warnings()
                .iter()
                .any(|w| w.contains("dashboard.host") && w.contains("under server.hub_host"))
        };
        let secure = parse(&on("dashboard.hub.example.com")).unwrap();
        assert!(!warned(&secure), "{:?}", secure.warnings());
        let other = parse(&on("dash.hub.example.com")).unwrap();
        assert!(warned(&other));
        let plain_base = BASE.replace(
            "hub_host = \"hub.example.com\"\n",
            "hub_host = \"hub.example.com\"\nallow_insecure_cookies = true\n",
        );
        let plain = |name: &str| HubConfig::parse(&format!("{plain_base}{}", on(name))).unwrap();
        assert!(warned(&plain("dashboard.hub.example.com")));
        assert!(warned(&plain("dash.hub.example.com")));
    }

    #[test]
    fn the_examples_name_left_in_place_is_warned_of() {
        let on = "[dashboard]\nenabled = true\nhost = \"dashboard.example.com\"\n";
        let words = |config: &HubConfig| {
            config
                .warnings()
                .into_iter()
                .find(|w| w.contains("still the example's name"))
        };
        // A Hub under example.com is the example itself: nothing to say.
        assert!(words(&parse(on).unwrap()).is_none());
        // Any other Hub that kept the example's name is told to change it.
        let other = BASE.replace("hub.example.com", "hub.corp.test");
        let config = HubConfig::parse(&format!("{other}{on}")).unwrap();
        let warning = words(&config).expect("a warning");
        assert!(
            warning.contains("dashboard.hub.corp.test")
                && warning.contains("dashboard.enabled = false"),
            "{warning}"
        );
        // A dashboard that is off says nothing.
        let off = HubConfig::parse(&format!(
            "{other}[dashboard]\nhost = \"dashboard.example.com\"\n"
        ))
        .unwrap();
        assert!(words(&off).is_none());
    }
}
