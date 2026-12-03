//! Profiles: a server address and a token under a name, kept in the user's
//! configuration directory. The file holds tokens, so only its owner may
//! read it.

use crate::output::{Failure, Result};
use openseat_types::api::Timestamp;
use openseat_types::id::TokenId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The profile used when none is named.
pub const DEFAULT_PROFILE: &str = "default";

const FILE_NAME: &str = "config.toml";

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// The label and expiry of the token, by which `logout` finds it on the
    /// server to revoke it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<Timestamp>,
    /// The token's id, when the server sent it at sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<TokenId>,
}

// A token must not reach a log or a panic message through `{:?}`.
impl std::fmt::Debug for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Profile")
            .field("server", &self.server)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFile {
    /// The profile used when none is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

/// The directory of the configuration file: `OPENSEAT_CONFIG_DIR` when set,
/// otherwise the platform's place for a user's configuration.
pub fn config_dir() -> Result<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(dir) = var("OPENSEAT_CONFIG_DIR") {
        return Ok(PathBuf::from(dir));
    }
    if let Some(dir) = var("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(dir).join("openseat"));
    }
    if cfg!(windows)
        && let Some(dir) = var("APPDATA")
    {
        return Ok(PathBuf::from(dir).join("openseat"));
    }
    let home = var("HOME").or_else(|| var("USERPROFILE")).ok_or_else(|| {
        Failure::usage(
            "no home directory is set; set OPENSEAT_CONFIG_DIR to the directory for the configuration",
        )
    })?;
    let home = PathBuf::from(home);
    Ok(if cfg!(target_os = "macos") {
        home.join("Library/Application Support/openseat")
    } else {
        home.join(".config/openseat")
    })
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join(FILE_NAME))
}

#[cfg(unix)]
fn check_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path)
        .map_err(|e| Failure::usage(format!("cannot read {}: {e}", path.display())))?;
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(Failure::usage(format!(
            "{} holds tokens but other users of this machine can read it (mode {mode:o}). \
             Run `chmod 600 {}` and try again; if someone may have read it, sign in again to replace the token.",
            path.display(),
            path.display()
        )));
    }
    Ok(())
}

// Other systems keep a user's configuration directory private by default.
#[cfg(not(unix))]
fn check_private(_path: &Path) -> Result<()> {
    Ok(())
}

impl ConfigFile {
    /// Reads the file. A file that does not exist is an empty configuration.
    pub fn load() -> Result<ConfigFile> {
        Self::load_from(&config_path()?)
    }

    pub fn load_from(path: &Path) -> Result<ConfigFile> {
        if !path.exists() {
            return Ok(ConfigFile::default());
        }
        check_private(path)?;
        let text = std::fs::read_to_string(path)
            .map_err(|e| Failure::usage(format!("cannot read {}: {e}", path.display())))?;
        toml::from_str(&text).map_err(|e| {
            Failure::usage(format!(
                "{} is not a valid configuration: {e}. Correct it, or delete it and sign in again.",
                path.display()
            ))
        })
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_path()?)
    }

    /// Writes the file so that it never exists with wider permissions: a
    /// private temporary file is written and then renamed over it.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let fail = |what: &str, e: std::io::Error| {
            Failure::usage(format!("cannot {what} {}: {e}", path.display()))
        };
        let dir = path
            .parent()
            .ok_or_else(|| Failure::usage("the configuration path has no directory"))?;
        create_private_dir(dir).map_err(|e| fail("create the directory of", e))?;
        let text = toml::to_string(self)
            .map_err(|e| Failure::usage(format!("the configuration could not be written: {e}")))?;
        let tmp = dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
        // A leftover of a run that was killed would keep its old permissions.
        let _ = std::fs::remove_file(&tmp);
        write_private(&tmp, text.as_bytes()).map_err(|e| fail("write", e))?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            fail("replace", e)
        })
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// The Git source each space was last deployed from with this CLI, by
/// profile and space, so that `deploy --from-source` asks only when
/// someone else set the source since (stage 2b §4). Kept beside the
/// configuration, in a file of its own that holds no token.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployedSources {
    #[serde(default)]
    pub profiles: BTreeMap<String, BTreeMap<String, RememberedSource>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedSource {
    /// The server of the profile then: another server's space of the same
    /// name is another space.
    pub server: String,
    pub integration: String,
    pub repository: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub path: String,
    pub set_by: String,
    pub set_at: Timestamp,
    /// Who deployed from it: another user of the same profile has not
    /// seen this source.
    #[serde(default)]
    pub deployed_by: String,
}

const DEPLOYED_FILE_NAME: &str = "deployed-sources.toml";

impl DeployedSources {
    pub fn path() -> Result<PathBuf> {
        Ok(config_dir()?.join(DEPLOYED_FILE_NAME))
    }

    /// Reads the file. A file that is missing or cannot be read is
    /// nothing remembered: the CLI then asks, which is the safe side.
    pub fn load_from(path: &Path) -> DeployedSources {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, profile: &str, server: &str, space: &str) -> Option<&RememberedSource> {
        self.profiles
            .get(profile)?
            .get(space)
            .filter(|r| r.server == server)
    }

    pub fn set(&mut self, profile: &str, space: &str, source: RememberedSource) {
        self.profiles
            .entry(profile.to_owned())
            .or_default()
            .insert(space.to_owned(), source);
    }

    /// Writes the file as the configuration is written: a private
    /// temporary file renamed over it.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let fail = |what: &str, e: std::io::Error| {
            Failure::usage(format!("cannot {what} {}: {e}", path.display()))
        };
        let dir = path
            .parent()
            .ok_or_else(|| Failure::usage("the path has no directory"))?;
        create_private_dir(dir).map_err(|e| fail("create the directory of", e))?;
        let text = toml::to_string(self)
            .map_err(|e| Failure::usage(format!("{} could not be written: {e}", path.display())))?;
        let tmp = dir.join(format!(".{DEPLOYED_FILE_NAME}.{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        write_private(&tmp, text.as_bytes()).map_err(|e| fail("write", e))?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            fail("replace", e)
        })
    }
}

/// What the command line and the environment say about the server.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    pub server: Option<String>,
    pub profile: Option<String>,
}

/// The server a command talks to, and the token it presents.
#[derive(Clone)]
pub struct Target {
    pub profile: String,
    pub server: String,
    pub token: Option<String>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Puts an address in one form: with a scheme, without a trailing slash.
pub fn normalize_server(server: &str) -> Result<String> {
    let server = server.trim().trim_end_matches('/');
    let with_scheme = if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    };
    let rest = with_scheme
        .strip_prefix("https://")
        .or_else(|| with_scheme.strip_prefix("http://"))
        .ok_or_else(|| {
            Failure::usage(format!(
                "`{server}` is not a server address; write it like https://hub.example.com"
            ))
        })?;
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', ' ']) {
        return Err(Failure::usage(format!(
            "`{server}` is not a server address; write only the scheme and host, like https://hub.example.com"
        )));
    }
    Ok(with_scheme)
}

impl Overrides {
    pub fn profile_name(&self, file: &ConfigFile) -> String {
        self.profile
            .clone()
            .or_else(|| env("OPENSEAT_PROFILE"))
            .or_else(|| file.current.clone())
            .unwrap_or_else(|| DEFAULT_PROFILE.to_owned())
    }

    /// The server address from `--server` or `OPENSEAT_SERVER`.
    pub fn server(&self) -> Option<String> {
        self.server.clone().or_else(|| env("OPENSEAT_SERVER"))
    }

    /// Finds the server and token: `--server` and the environment first,
    /// then the profile.
    pub fn resolve(&self) -> Result<Target> {
        let server = self.server();
        let token = env("OPENSEAT_TOKEN");
        // With both given, as in CI, the file is not needed and not read.
        if let (Some(server), Some(token)) = (&server, &token) {
            return Ok(Target {
                profile: self
                    .profile
                    .clone()
                    .unwrap_or_else(|| DEFAULT_PROFILE.to_owned()),
                server: normalize_server(server)?,
                token: Some(token.clone()),
            });
        }
        let file = ConfigFile::load()?;
        let name = self.profile_name(&file);
        let profile = file.profiles.get(&name);
        if self.profile.is_some() && profile.is_none() && server.is_none() {
            return Err(Failure::usage(format!(
                "there is no profile `{name}`; create it with `openseat login --profile {name} --server <address>`"
            )));
        }
        let server = match server.or_else(|| profile.map(|p| p.server.clone())) {
            Some(server) => normalize_server(&server)?,
            None => {
                return Err(Failure::NotSignedIn(
                    "no server is set. Sign in with `openseat login --server <address>`, \
                     or set OPENSEAT_SERVER and OPENSEAT_TOKEN."
                        .to_owned(),
                ));
            }
        };
        // A stored token belongs to the server it was issued by. It is never
        // sent to another address given on the command line.
        let stored = profile
            .filter(|p| normalize_server(&p.server).ok().as_deref() == Some(server.as_str()))
            .and_then(|p| p.token.clone());
        Ok(Target {
            profile: name,
            server,
            token: token.or(stored),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_gets_a_scheme_and_loses_its_slash() {
        assert_eq!(
            normalize_server("hub.example.com/").unwrap(),
            "https://hub.example.com"
        );
        assert_eq!(
            normalize_server("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
    }

    #[test]
    fn an_address_with_a_path_or_credentials_is_refused() {
        for bad in [
            "",
            "ftp://x",
            "https://hub/api",
            "https://user:pw@hub",
            "https://hub?x",
        ] {
            assert!(normalize_server(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn remembered_sources_are_per_profile_server_and_space() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deployed-sources.toml");
        assert_eq!(
            DeployedSources::load_from(&path),
            DeployedSources::default()
        );
        let source = RememberedSource {
            server: "https://hub.example.com".into(),
            integration: "github".into(),
            repository: "acme/app".into(),
            git_ref: "main".into(),
            path: ".".into(),
            set_by: "bob".into(),
            set_at: Timestamp::from_millis(5),
            deployed_by: "alice".into(),
        };
        let mut file = DeployedSources::default();
        file.set("work", "sales", source.clone());
        file.save_to(&path).unwrap();
        let read = DeployedSources::load_from(&path);
        assert_eq!(read, file);
        assert_eq!(
            read.get("work", "https://hub.example.com", "sales"),
            Some(&source)
        );
        assert_eq!(read.get("work", "https://other.example.com", "sales"), None);
        assert_eq!(read.get("home", "https://hub.example.com", "sales"), None);
        assert_eq!(read.get("work", "https://hub.example.com", "other"), None);
        std::fs::write(&path, "not [ toml").unwrap();
        assert_eq!(
            DeployedSources::load_from(&path),
            DeployedSources::default()
        );
    }

    #[test]
    fn a_saved_file_reads_back_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        let mut file = ConfigFile {
            current: Some("work".into()),
            ..ConfigFile::default()
        };
        file.profiles.insert(
            "work".into(),
            Profile {
                server: "https://hub.example.com".into(),
                token: Some("ost_secret".into()),
                username: Some("alice".into()),
                token_label: None,
                token_expires_at: Some(Timestamp::from_millis(1000)),
                token_id: None,
            },
        );
        file.save_to(&path).unwrap();
        assert_eq!(ConfigFile::load_from(&path).unwrap(), file);
        // Saving again replaces the file.
        file.current = None;
        file.save_to(&path).unwrap();
        assert_eq!(ConfigFile::load_from(&path).unwrap(), file);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_and_a_readable_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("openseat").join("config.toml");
        ConfigFile::default().save_to(&path).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let Err(Failure::Usage(message)) = ConfigFile::load_from(&path) else {
            panic!("a world-readable file was read");
        };
        assert!(message.contains("chmod 600"), "{message}");
    }

    #[test]
    fn a_profile_does_not_show_its_token_when_debug_printed() {
        let profile = Profile {
            server: "https://hub".into(),
            token: Some("ost_secret".into()),
            ..Profile::default()
        };
        assert!(!format!("{profile:?}").contains("ost_secret"));
    }
}
