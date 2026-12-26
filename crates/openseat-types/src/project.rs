//! The project file, `openseat.toml`, schema 1.

use crate::error::{Error, ErrorCode, Result};
use crate::id::SpaceName;
use crate::params::{ParamDecls, ParamEntry, VariantName};
use crate::schedule::Missed;
use crate::settings::{
    CapacitySettings, CompatSettings, JobSettings, LaunchSettings, ResourceSettings,
    RetentionSettings, SessionSettings, SpaceSettings, VariantSettings,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The name of the project file at the root of a bundle.
pub const FILE_NAME: &str = "openseat.toml";

/// The schema version this release reads and writes.
pub const SCHEMA_VERSION: u32 = 1;

/// The largest project file accepted, in bytes.
pub const MAX_SIZE: usize = 64 * 1024;

/// Who may open a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Private,
    AllUsers,
    Public,
}

/// The `[space]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceTable {
    pub name: SpaceName,
    /// The content type. Always explicit; never guessed at deploy time.
    #[serde(rename = "type")]
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The `[access]` table, applied only when the space is created.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessTable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
}

/// The `[backend]` table (stage 4): where the space runs. Read at its
/// first deployment; afterwards a name other than the space's backend
/// fails the plan phase.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendTable {
    /// A backend of the Hub's configuration. Without it, the space's
    /// backend, or the default one for a new space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// An image of the backend. Has no effect on a backend without images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// A value of a type setting in `[runtime]`. The content type declares which
/// settings exist; they are texts.
pub type RuntimeTable = BTreeMap<String, String>;

/// A parsed project file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectFile {
    pub schema_version: u32,
    pub space: SpaceTable,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runtime: RuntimeTable,
    #[serde(default, skip_serializing_if = "is_default")]
    pub capacity: CapacitySettings,
    #[serde(default, skip_serializing_if = "is_default")]
    pub session: SessionSettings,
    #[serde(default, skip_serializing_if = "is_default")]
    pub launch: LaunchSettings,
    #[serde(default, skip_serializing_if = "is_default")]
    pub resources: ResourceSettings,
    #[serde(default, skip_serializing_if = "is_default")]
    pub retention: RetentionSettings,
    /// Settings of a job-kind space: scripts and documents.
    #[serde(default, skip_serializing_if = "is_default")]
    pub job: JobSettings,
    /// Settings for programs written for another server (stage 3b).
    #[serde(default, skip_serializing_if = "is_default")]
    pub compat: CompatSettings,
    #[serde(default, skip_serializing_if = "is_default")]
    pub access: AccessTable,
    /// The parameters of a job (stage 3d), by name, as written. Checked
    /// by [`ProjectFile::params`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, ParamEntry>,
    /// The variants of a document (stage 3d), by name, as written. They
    /// are space settings; checked in the plan phase.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<VariantName, VariantEntry>,
    /// Where the space runs (stage 4).
    #[serde(default, skip_serializing_if = "is_default")]
    pub backend: BackendTable,
}

/// A `[variants.<name>]` table of the project file, as written.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariantEntry {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, toml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed: Option<Missed>,
}

impl VariantEntry {
    /// The table as space settings. A TOML local date becomes its text; a
    /// value JSON cannot hold, such as a float that is not finite, or a
    /// date with a time, becomes something its parameter's check refuses.
    pub fn settings(&self) -> VariantSettings {
        VariantSettings {
            params: self
                .params
                .iter()
                .map(|(name, value)| (name.clone(), toml_to_json(value)))
                .collect(),
            schedule: self.schedule.clone(),
            timezone: self.timezone.clone(),
            missed: self.missed,
        }
    }

    /// The settings as a project file writes them.
    pub fn from_settings(settings: &VariantSettings) -> VariantEntry {
        VariantEntry {
            params: settings
                .params
                .iter()
                .filter_map(|(name, value)| json_to_toml(value).map(|v| (name.clone(), v)))
                .collect(),
            schedule: settings.schedule.clone(),
            timezone: settings.timezone.clone(),
            missed: settings.missed,
        }
    }
}

fn toml_to_json(value: &toml::Value) -> serde_json::Value {
    use serde_json::Value as Json;
    match value {
        toml::Value::String(s) => Json::String(s.clone()),
        toml::Value::Integer(n) => Json::from(*n),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f).map_or(Json::Null, Json::Number),
        toml::Value::Boolean(b) => Json::Bool(*b),
        // A date is text; one with a time or an offset is text that no
        // date parameter takes.
        toml::Value::Datetime(d) => Json::String(d.to_string()),
        toml::Value::Array(_) | toml::Value::Table(_) => Json::Null,
    }
}

fn json_to_toml(value: &serde_json::Value) -> Option<toml::Value> {
    use serde_json::Value as Json;
    Some(match value {
        Json::String(s) => toml::Value::String(s.clone()),
        Json::Bool(b) => toml::Value::Boolean(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) => toml::Value::Integer(i),
            None => toml::Value::Float(n.as_f64()?),
        },
        Json::Null | Json::Array(_) | Json::Object(_) => return None,
    })
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl ProjectFile {
    /// Reads a project file. An unknown key is an error, so that a misspelt
    /// setting is not silently ignored.
    pub fn parse(text: &str) -> Result<ProjectFile> {
        let bad = |message: String| Error::new(ErrorCode::PlanInvalidProjectFile, message);
        if text.len() > MAX_SIZE {
            return Err(bad(format!(
                "{FILE_NAME} is larger than {} KiB",
                MAX_SIZE / 1024
            )));
        }
        // The version is read first, so that a file of a later schema gets a
        // message about its version and not about a key this release lacks.
        let table: toml::Table = text
            .parse()
            .map_err(|e| bad(format!("{FILE_NAME} is not valid TOML: {e}")))?;
        match table
            .get("schema_version")
            .and_then(toml::Value::as_integer)
        {
            Some(v) if v == i64::from(SCHEMA_VERSION) => {}
            Some(v) => {
                return Err(bad(format!(
                    "{FILE_NAME} has schema_version = {v}; this server reads schema_version = {SCHEMA_VERSION}"
                )));
            }
            None => {
                return Err(bad(format!(
                    "{FILE_NAME} must begin with `schema_version = {SCHEMA_VERSION}`"
                )));
            }
        }
        // Text with U+0000 is stored by neither database (C39).
        if crate::text::table_holds_nul(&table) {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "{FILE_NAME} holds the character U+0000 (NUL), which the Hub does not \
                     store; remove it"
                ),
            ));
        }
        let file: ProjectFile = table
            .try_into()
            .map_err(|e| bad(format!("{FILE_NAME} is not valid: {e}")))?;
        if file.space.content_type.is_empty() {
            return Err(bad(format!("{FILE_NAME}: `[space] type` is empty")));
        }
        for (key, value) in [("name", &file.backend.name), ("image", &file.backend.image)] {
            if let Some(value) = value
                && !crate::config::is_backend_name(value)
            {
                return Err(bad(format!(
                    "{FILE_NAME}: `[backend] {key}` `{value}` may only have lower-case letters, digits and single `-`, and starts with a letter and ends with a letter or a digit"
                )));
            }
        }
        Ok(file)
    }

    /// Writes the file as `openseat init` does.
    pub fn to_toml(&self) -> String {
        toml::to_string(self).expect("a project file serialises to TOML")
    }

    /// The parameters the file declares, checked. Empty without a
    /// `[params]` table. A fault is `params.invalid`.
    pub fn params(&self) -> Result<ParamDecls> {
        ParamDecls::from_table(&self.params)
    }

    /// The space settings the file sets.
    pub fn settings(&self) -> SpaceSettings {
        SpaceSettings {
            capacity: self.capacity.clone(),
            session: self.session.clone(),
            launch: self.launch.clone(),
            resources: self.resources.clone(),
            retention: self.retention.clone(),
            job: self.job.clone(),
            compat: self.compat.clone(),
            variants: self
                .variants
                .iter()
                .map(|(name, entry)| (name.clone(), entry.settings()))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Identity, Network};
    use crate::units::{ByteSize, Duration};

    #[test]
    fn a_project_file_refuses_a_key_this_release_does_not_know() {
        // Kept stored fields (C13) do not soften what a person writes.
        for extra in ["\nfuture = 1\n", "\n[capacity]\nfuture = 1\n"] {
            let text =
                format!("schema_version = 1\n[space]\nname = \"a\"\ntype = \"shiny-r\"\n{extra}");
            assert!(ProjectFile::parse(&text).is_err(), "{text}");
        }
    }

    /// Which galaxy a space is in is changed by its own routes alone.
    #[test]
    fn a_project_file_names_no_galaxy() {
        for key in ["galaxy", "owner"] {
            let text = format!(
                "schema_version = 1\n[space]\nname = \"a\"\ntype = \"shiny-r\"\n{key} = \"x\"\n"
            );
            let refused = ProjectFile::parse(&text).unwrap_err();
            assert!(refused.to_string().contains(key), "{refused}");
        }
    }

    const EXAMPLE: &str = r#"
schema_version = 1

[space]
name = "sales-dashboard"
type = "shiny-r"
title = "Sales dashboard"

[runtime]
r = "4.5"
entrypoint = "app.R"

[capacity]
min_instances = 0
max_instances = 5
slots_per_instance = 10
spare_slots = 2
idle_timeout = "10m"
startup_timeout = "2m"

[session]
session_idle_timeout = "15m"
identity = "header"

[launch]
env = { SHINY_LOG_LEVEL = "INFO" }

[resources]
cpu = 2.0
memory = "4GiB"
network = "deny"

[access]
visibility = "all_users"
"#;

    #[test]
    fn the_example_of_the_specification_parses() {
        let p = ProjectFile::parse(EXAMPLE).unwrap();
        assert_eq!(p.space.name.as_str(), "sales-dashboard");
        assert_eq!(p.space.content_type, "shiny-r");
        assert_eq!(p.runtime["entrypoint"], "app.R");
        assert_eq!(p.capacity.max_instances, Some(5));
        assert_eq!(p.capacity.idle_timeout, Some(Duration::from_mins(10)));
        assert_eq!(p.session.identity, Some(Identity::Header));
        assert_eq!(p.launch.env["SHINY_LOG_LEVEL"], "INFO");
        assert_eq!(p.resources.cpu, Some(2.0));
        assert_eq!(p.resources.memory, Some(ByteSize::from_gib(4)));
        assert_eq!(p.resources.network, Some(Network::Deny));
        assert_eq!(p.access.visibility, Some(Visibility::AllUsers));
        assert_eq!(p.settings().capacity.spare_slots, Some(2));
    }

    #[test]
    fn a_written_file_reads_back_the_same() {
        let p = ProjectFile::parse(EXAMPLE).unwrap();
        assert_eq!(ProjectFile::parse(&p.to_toml()).unwrap(), p);
    }

    #[test]
    fn a_nul_anywhere_in_the_file_is_refused() {
        let head = "schema_version = 1\n[space]\nname = \"api\"\ntype = \"fastapi\"\n";
        for added in [
            "title = \"a\\u0000b\"\n",
            "[env]\n\"A\\u0000\" = \"1\"\n",
            "[env]\nA = \"\\U00000000\"\n",
        ] {
            let e = ProjectFile::parse(&format!("{head}{added}")).unwrap_err();
            assert_eq!(e.code, ErrorCode::RequestInvalid, "{added}");
            assert!(e.message.contains("U+0000"), "{}", e.message);
        }
        // In a literal string `\u0000` is six characters, not a NUL.
        ProjectFile::parse(&format!("{head}title = '\\u0000'\n")).unwrap();
    }

    #[test]
    fn the_smallest_file_is_accepted() {
        let p =
            ProjectFile::parse("schema_version = 1\n[space]\nname = \"api\"\ntype = \"fastapi\"\n")
                .unwrap();
        assert_eq!(p.settings(), SpaceSettings::default());
        assert!(!p.to_toml().contains("[capacity]"));
    }

    fn refused(text: &str) -> String {
        let e = ProjectFile::parse(text).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
        e.message
    }

    #[test]
    fn invalid_files_are_refused_with_a_reason() {
        let head = "schema_version = 1\n[space]\nname = \"a\"\ntype = \"fastapi\"\n";
        assert!(refused("not toml [").contains("not valid TOML"));
        assert!(refused("[space]\nname = \"a\"\ntype = \"x\"\n").contains("must begin"));
        assert!(refused(&head.replace("= 1", "= 2")).contains("schema_version = 2"));
        assert!(refused("schema_version = 1\n").contains("space"));
        assert!(refused(&head.replace("\"a\"", "\"Not A Label\"")).contains("space name"));
        assert!(refused(&head.replace("\"fastapi\"", "\"\"")).contains("type"));
        assert!(refused(&format!("{head}[capacity]\nmax_instance = 3\n")).contains("max_instance"));
        assert!(
            refused(&format!("{head}[capacity]\nidle_timeout = 600\n")).contains("idle_timeout")
        );
        assert!(
            refused(&format!("{head}[capacity]\nidle_timeout = \"10 min\"\n")).contains("duration")
        );
        assert!(refused(&format!("{head}[resources]\nmemory = \"4GB\"\n")).contains("size"));
        assert!(
            refused(&format!("{head}[access]\nvisibility = \"everyone\"\n")).contains("everyone")
        );
        assert!(refused(&format!("{head}[surprise]\nx = 1\n")).contains("surprise"));
        assert!(refused(&format!("{head}[runtime]\npython = 3.13\n")).contains("python"));
        assert!(refused(&format!("{head}# {}\n", "x".repeat(MAX_SIZE))).contains("larger"));
    }

    #[test]
    fn the_backend_table_names_a_backend_and_an_image() {
        let head = "schema_version = 1\n[space]\nname = \"a\"\ntype = \"fastapi\"\n";
        let p = ProjectFile::parse(&format!(
            "{head}[backend]\nname = \"gpu\"\nimage = \"ubuntu-24\"\n"
        ))
        .unwrap();
        assert_eq!(p.backend.name.as_deref(), Some("gpu"));
        assert_eq!(p.backend.image.as_deref(), Some("ubuntu-24"));
        assert_eq!(ProjectFile::parse(&p.to_toml()).unwrap(), p);
        // Without it, nothing is written: the file serialises as before.
        let plain = ProjectFile::parse(head).unwrap();
        assert_eq!(plain.backend, BackendTable::default());
        assert!(!plain.to_toml().contains("backend"));
        assert!(!serde_json::to_string(&plain).unwrap().contains("backend"));
        assert!(refused(&format!("{head}[backend]\nname = \"a b\"\n")).contains("[backend] name"));
        assert!(
            refused(&format!("{head}[backend]\nimage = \"a/b\"\n")).contains("[backend] image")
        );
        assert!(refused(&format!("{head}[backend]\nkind = \"x\"\n")).contains("kind"));
    }

    #[test]
    fn the_session_table_holds_pass_authorization() {
        let head = "schema_version = 1\n[space]\nname = \"a\"\ntype = \"fastapi\"\n";
        let p =
            ProjectFile::parse(&format!("{head}[session]\npass_authorization = true\n")).unwrap();
        assert_eq!(p.settings().session.pass_authorization, Some(true));
        assert_eq!(ProjectFile::parse(&p.to_toml()).unwrap(), p);
        let plain = ProjectFile::parse(head).unwrap().settings();
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("pass_authorization")
        );
        assert!(
            refused(&format!("{head}[session]\npass_authorization = \"yes\"\n"))
                .contains("pass_authorization")
        );
    }

    #[test]
    fn the_compat_table_holds_connect_identity() {
        let head = "schema_version = 1\n[space]\nname = \"a\"\ntype = \"fastapi\"\n";
        let p = ProjectFile::parse(&format!("{head}[compat]\nconnect_identity = true\n")).unwrap();
        assert_eq!(p.settings().compat.connect_identity, Some(true));
        assert_eq!(ProjectFile::parse(&p.to_toml()).unwrap(), p);
        // Unset, it is left out of the stored settings.
        let plain = ProjectFile::parse(head).unwrap().settings();
        assert!(!serde_json::to_string(&plain).unwrap().contains("compat"));
        assert!(
            refused(&format!("{head}[compat]\nconnect_identity = \"yes\"\n"))
                .contains("connect_identity")
        );
        assert!(refused(&format!("{head}[compat]\nother = true\n")).contains("other"));
    }

    #[test]
    fn the_job_table_holds_a_schedule() {
        let text = "schema_version = 1\n[space]\nname = \"sales-report\"\ntype = \"quarto\"\n\
                    [job]\nschedule = \"0 7 * * 1-5\"\ntimezone = \"Europe/Warsaw\"\n\
                    missed = \"run_once\"\n";
        let job = ProjectFile::parse(text).unwrap().settings().job;
        assert_eq!(job.schedule.as_deref(), Some("0 7 * * 1-5"));
        assert_eq!(job.timezone.as_deref(), Some("Europe/Warsaw"));
        assert_eq!(job.missed, Some(crate::schedule::Missed::RunOnce));
        let head = "schema_version = 1\n[space]\nname = \"a\"\ntype = \"quarto\"\n";
        assert!(refused(&format!("{head}[job]\nmissed = \"always\"\n")).contains("always"));
    }

    #[test]
    fn the_params_table_declares_parameters() {
        let head = "schema_version = 1\n[space]\nname = \"report\"\ntype = \"quarto\"\n";
        let text = format!(
            "{head}[params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n\
             choices = [\"EMEA\", \"APAC\"]\n[params.day]\ntype = \"date\"\n\
             default = 2026-01-01\n"
        );
        let p = ProjectFile::parse(&text).unwrap();
        let params = p.params().unwrap();
        assert_eq!(params.len(), 2);
        assert_eq!(params.types()["day"], crate::params::ParamType::Date);
        assert_eq!(ProjectFile::parse(&p.to_toml()).unwrap(), p);
        // Without the table nothing changes: no parameters, and nothing
        // written.
        let plain = ProjectFile::parse(head).unwrap();
        assert!(plain.params().unwrap().is_empty());
        assert!(!plain.to_toml().contains("params"));
        // An unknown key of a parameter is a fault of the file; a value
        // that breaks a rule is `params.invalid`.
        assert!(
            refused(&format!(
                "{head}[params.a]\ntype = \"string\"\ndefault = \"x\"\nhelp = 1\n"
            ))
            .contains("help")
        );
        let wrong = ProjectFile::parse(&format!(
            "{head}[params.a]\ntype = \"integer\"\ndefault = \"x\"\n"
        ))
        .unwrap();
        assert_eq!(wrong.params().unwrap_err().code, ErrorCode::ParamsInvalid);
    }

    #[test]
    fn variants_are_read_as_settings() {
        let text = r#"
schema_version = 1

[space]
name = "sales-report"
type = "quarto"

[params.region]
type = "string"
default = "EMEA"

[params.day]
type = "date"
default = 2026-01-01

[variants.apac]
params = { region = "APAC", day = 2026-11-28 }
schedule = "0 6 * * 1"
timezone = "Asia/Singapore"
"#;
        let file = ProjectFile::parse(text).unwrap();
        let settings = file.settings();
        let apac = &settings.variants[&crate::params::VariantName::parse("apac").unwrap()];
        assert_eq!(apac.params["region"], "APAC");
        assert_eq!(apac.params["day"], "2026-11-28");
        assert_eq!(apac.schedule.as_deref(), Some("0 6 * * 1"));
        file.params()
            .unwrap()
            .complete(&apac.given())
            .expect("the values fit");
        // Written back, the file reads as the same.
        assert_eq!(ProjectFile::parse(&file.to_toml()).unwrap(), file);
        // Unknown keys are a fault of the file.
        let bad = format!("{text}help = 1\n");
        assert_eq!(
            ProjectFile::parse(&bad).unwrap_err().code,
            ErrorCode::PlanInvalidProjectFile
        );
        // The settings convert back to the table.
        assert_eq!(VariantEntry::from_settings(apac).settings(), apac.clone());
    }
}
