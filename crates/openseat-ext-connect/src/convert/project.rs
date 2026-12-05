//! The generated project file, written through the Hub's own project file
//! type and its TOML writer: no value is pasted into TOML text.

use super::{Refusal, codes, refusal};
use openseat_types::id::SpaceName;
use openseat_types::project::{AccessTable, ProjectFile, SCHEMA_VERSION, SpaceTable};
use openseat_types::settings::CompatSettings;
use std::collections::BTreeMap;

/// The project file of a converted bundle: the type, its settings, the
/// interpreter version and `[compat] connect_identity = true`. No other
/// space setting: a first deployment takes the type's defaults, and later
/// ones keep the space's own (C5).
pub(crate) fn write(
    space: &SpaceName,
    content_type: &str,
    settings: &BTreeMap<String, String>,
    interpreter: Option<&(String, String)>,
) -> Result<Vec<u8>, Refusal> {
    let mut runtime = settings.clone();
    if let Some((language, version)) = interpreter {
        runtime.insert(language.clone(), version.clone());
    }
    let file = ProjectFile {
        schema_version: SCHEMA_VERSION,
        space: SpaceTable {
            name: space.clone(),
            content_type: content_type.to_owned(),
            title: None,
        },
        runtime,
        capacity: Default::default(),
        session: Default::default(),
        launch: Default::default(),
        resources: Default::default(),
        retention: Default::default(),
        job: Default::default(),
        access: AccessTable::default(),
        params: Default::default(),
        variants: Default::default(),
        backend: Default::default(),
        compat: CompatSettings {
            connect_identity: Some(true),
        },
    };
    let text = file.to_toml();
    // What was written must read back as the same file; anything else is a
    // fault of this converter, reported rather than stored.
    match ProjectFile::parse(&text) {
        Ok(read) if read == file => Ok(text.into_bytes()),
        Ok(_) => Err(refusal(
            codes::MANIFEST_INVALID,
            "the generated openseat.toml does not read back as written",
            None,
        )),
        Err(e) => Err(refusal(
            codes::MANIFEST_INVALID,
            format!("the generated openseat.toml is not valid: {}", e.message),
            None,
        )),
    }
}
