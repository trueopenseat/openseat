//! The choice of an image for a deployment (stage 4.3, piece 4.3-G, §4 of
//! the design, C81).
//!
//! A backend whose kind has images declares them as its platforms. For a
//! deployment to such a backend:
//!
//! 1.  `[backend] image = "<name>"` in the project file names the image.
//!     A name no `[[images]]` entry has is `backend.image_unknown`.
//! 2.  Otherwise the first usable image, in the order of the
//!     configuration, with an interpreter that matches what the bundle's
//!     lockfile asks for (or `[runtime] python` / `r`), by stage 1's rule
//!     (`match_interpreter`). None: `restore.interpreter_unavailable`.
//!
//! The image chosen must be usable (`backend.image_unusable`) and in the
//! runtime's storage (`backend.image_missing`). The choice is made after
//! the backend is chosen and before the content type plans, which then
//! sees the image's platform.
//!
//! Each image id a backend reports is recorded (`record_image`) with the
//! interpreters and tools configured for it when it is first seen; a
//! later record changes only its state, its reason and when it was
//! checked.

use openseat_exec::FoundImage;
use openseat_exec::backend::{ImageUse, Interpreter};
use openseat_exec::env::{Platform, interpreters, lock_hosts};
use openseat_store::model::{ImageRow, StoredImageState};
use openseat_types::api::images::ImageState;
use openseat_types::config::InterpretersConfig;
use openseat_types::error::{Error, ErrorCode, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the bundle needs of an image: an interpreter of a language, of a
/// version or a requirement. No language: the bundle has no lockfile, and
/// any usable image will do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    /// `Python` or `R`.
    pub language: Option<&'static str>,
    /// Such as `3.12` or `>=3.11`.
    pub wanted: Option<String>,
}

impl Needs {
    /// What a bundle needs, read from the lockfile at its top (`uv.lock`,
    /// `pylock.toml` or `renv.lock`, in that order) and the project file's
    /// `[runtime]`, which wins over the lockfile. An unreadable lockfile
    /// is the plan's to refuse; here it asks for nothing.
    pub fn of_bundle(bundle_dir: &Path, runtime: &BTreeMap<String, String>) -> Needs {
        for (file, language, setting) in [
            ("uv.lock", "Python", "python"),
            ("pylock.toml", "Python", "python"),
            ("renv.lock", "R", "r"),
        ] {
            let path = bundle_dir.join(file);
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let recorded = lock_hosts::kind_of(file)
                .and_then(|kind| {
                    let text = std::fs::read_to_string(&path).ok()?;
                    lock_hosts::read(kind, &text).ok()
                })
                .and_then(|info| {
                    if language == "R" {
                        info.r_version
                    } else {
                        info.requires_python
                    }
                });
            return Needs {
                language: Some(language),
                wanted: runtime.get(setting).cloned().or(recorded),
            };
        }
        Needs::default()
    }
}

/// The interpreters a row records, as the Hub configured them.
pub fn interpreters_of(row: &ImageRow) -> InterpretersConfig {
    serde_json::from_str(&row.interpreters).unwrap_or_default()
}

/// The tools a row records: each tool's directory, by name.
pub fn tools_of(row: &ImageRow) -> BTreeMap<String, PathBuf> {
    serde_json::from_str(&row.tools).unwrap_or_default()
}

/// The row of an image a backend found, as it is recorded. An image whose
/// self-test could not decide (the runtime refused or failed it) is not
/// recorded: no verdict is kept for it (C138(4)).
pub fn row_of(backend: &str, found: &FoundImage, now: i64) -> Option<ImageRow> {
    if found.undecided {
        return None;
    }
    let id = found.id.clone()?;
    let platform = found.platform.clone().unwrap_or(Platform {
        os: "unknown".into(),
        os_version: "unknown".into(),
        arch: "unknown".into(),
        libc: None,
    });
    // The toolchains are not recorded: what an image id has for programs is
    // the backend's to know, and an entry may name them later (RS10).
    let mut interpreters = found.interpreters.clone();
    interpreters.rust = Vec::new();
    Some(ImageRow {
        backend: backend.to_owned(),
        image_id: id,
        name: found.name.clone(),
        first_seen_at: now,
        checked_at: now,
        os: platform.os,
        os_version: platform.os_version,
        arch: platform.arch,
        interpreters: serde_json::to_string(&interpreters).unwrap_or_default(),
        tools: serde_json::to_string(&found.tools).unwrap_or_default(),
        r_platform: found.r_platform.clone(),
        state: match found.state {
            ImageState::Usable => StoredImageState::Usable,
            _ => StoredImageState::Unusable,
        },
        reason: found.reason.clone(),
    })
}

/// What a plan on the image of `row` needs of it.
pub fn use_of(row: &ImageRow) -> ImageUse {
    ImageUse {
        backend: row.backend.clone(),
        id: row.image_id.clone(),
        platform: Platform {
            os: row.os.clone(),
            os_version: row.os_version.clone(),
            arch: row.arch.clone(),
            libc: None,
        },
        interpreters: interpreters_of(row),
        tools: tools_of(row),
        r_platform: row.r_platform.clone(),
        programs: None,
    }
}

/// The platform a content type plans on, for the image of `row`: its
/// system, its interpreters' versions and its tools' names.
pub fn content_platform(row: &ImageRow) -> openseat_content::Platform {
    let interpreters = interpreters_of(row);
    openseat_content::Platform {
        os: row.os.clone(),
        os_version: row.os_version.clone(),
        arch: row.arch.clone(),
        python_versions: interpreters
            .python
            .iter()
            .map(|i| i.version.clone())
            .collect(),
        r_versions: interpreters.r.iter().map(|i| i.version.clone()).collect(),
        tools: tools_of(row).into_keys().collect(),
        // An image of a `podman` or `kubernetes` backend holds no Rust
        // and no Elixir.
        rust_versions: Vec::new(),
        elixir_versions: Vec::new(),
    }
}

/// Whether the image of `row` has what `needs` asks: an interpreter of the
/// language that matches the version; a lockfile that names its language
/// and no version needs an image with that language (C138(10)).
fn matches(needs: &Needs, row: &ImageRow) -> bool {
    let Some(language) = needs.language else {
        return true;
    };
    let configured = interpreters_of(row);
    let list = if language == "R" {
        &configured.r
    } else {
        &configured.python
    };
    let Some(wanted) = needs.wanted.as_deref() else {
        return !list.is_empty();
    };
    let installed: Vec<Interpreter> = list
        .iter()
        .map(|i| Interpreter {
            version: i.version.clone(),
            path: i.path.clone(),
        })
        .collect();
    interpreters::match_interpreter(language, wanted, &installed).is_ok()
}

/// Chooses the image of a deployment on the backend `backend` by §4's
/// rule, among the images it `found` (in the order of the configuration)
/// and their `records` (the store's rows of the backend). `wanted` is the
/// project file's `[backend] image`. `None` when the backend has no
/// images: then nothing is chosen, and `[backend] image` has no effect.
pub fn choose_image(
    backend: &str,
    wanted: Option<&str>,
    needs: &Needs,
    found: &[FoundImage],
    records: &[ImageRow],
) -> Result<Option<ImageRow>> {
    if found.is_empty() {
        return Ok(None);
    }
    let row = |image: &FoundImage| -> Result<ImageRow> {
        let Some(id) = image.id.as_deref() else {
            return Err(Error::new(
                ErrorCode::BackendImageMissing,
                format!(
                    "the image `{}` (`{}`) of the backend `{backend}` is not in the runtime \
                     user's storage, and nothing is pulled. The operator loads or builds it as \
                     the runtime user{}",
                    image.name,
                    image.reference,
                    image
                        .reason
                        .as_deref()
                        .map(|r| format!(" ({r})"))
                        .unwrap_or_default()
                ),
            ));
        };
        if image.state != ImageState::Usable {
            return Err(unusable(backend, &image.name, image.reason.as_deref()));
        }
        let row = records
            .iter()
            .find(|r| r.image_id == id)
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::BackendImageMissing,
                    format!(
                        "the image `{}` of the backend `{backend}` has no record yet; deploy again",
                        image.name
                    ),
                )
            })?;
        if row.state != StoredImageState::Usable {
            return Err(unusable(backend, &image.name, row.reason.as_deref()));
        }
        Ok(row)
    };
    if let Some(name) = wanted {
        let image = found.iter().find(|i| i.name == name).ok_or_else(|| {
            let names: Vec<&str> = found.iter().map(|i| i.name.as_str()).collect();
            Error::new(
                ErrorCode::BackendImageUnknown,
                format!(
                    "`[backend] image = \"{}\"` names no image of the backend `{backend}`; it has \
                     {}",
                    name.escape_default(),
                    names.join(", ")
                ),
            )
        })?;
        let chosen = row(image)?;
        if !matches(needs, &chosen) {
            return Err(no_interpreter(backend, needs, &[chosen]));
        }
        return Ok(Some(chosen));
    }
    let mut usable = Vec::new();
    let mut first_error = None;
    for image in found {
        match row(image) {
            Ok(row) => usable.push(row),
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }
    if usable.is_empty() {
        return Err(first_error.unwrap_or_else(|| unusable(backend, "", None)));
    }
    match usable.iter().find(|row| matches(needs, row)) {
        Some(row) => Ok(Some(row.clone())),
        None => Err(no_interpreter(backend, needs, &usable)),
    }
}

pub(crate) fn unusable(backend: &str, name: &str, reason: Option<&str>) -> Error {
    Error::new(
        ErrorCode::BackendImageUnusable,
        format!(
            "the image `{name}` of the backend `{backend}` cannot be used: {}. The operator \
             corrects the image or its `[[images]]` entry; `openseat-hub check` shows its \
             self-test",
            reason.unwrap_or("its self-test did not pass")
        ),
    )
}

fn no_interpreter(backend: &str, needs: &Needs, rows: &[ImageRow]) -> Error {
    let language = needs.language.unwrap_or("Python");
    let offered: Vec<String> = rows
        .iter()
        .map(|row| {
            let configured = interpreters_of(row);
            let list = if language == "R" {
                configured.r
            } else {
                configured.python
            };
            let versions: Vec<String> = list.into_iter().map(|i| i.version).collect();
            format!(
                "`{}`: {}",
                row.name,
                if versions.is_empty() {
                    "none".to_owned()
                } else {
                    versions.join(", ")
                }
            )
        })
        .collect();
    Error::new(
        ErrorCode::RestoreInterpreterUnavailable,
        format!(
            "no image of the backend `{backend}` has a {language} interpreter for `{}` (the \
             images have {}). Ask for a version an image has, or ask the operator for an image \
             with this one",
            needs.wanted.as_deref().unwrap_or("any version"),
            offered.join("; ")
        ),
    )
}

impl<S: openseat_store::repo::Store + 'static> crate::Deployer<S> {
    /// `GET /api/v1/admin/images` (§5, piece 4.3-I, C141(4)): each
    /// configured image of each backend with images, in the order of the
    /// configuration, with the id its reference resolves to now and its
    /// state, and each older id recorded under its name that a stored
    /// version or an environment still refers to, oldest first: the ids
    /// the kind keeps with a keep tag. Each id with the spaces whose
    /// active version is on it, apart from those the retained versions
    /// on it, and the environments built on it. Ids recorded under a
    /// name no longer configured follow, under that name, marked as not configured. The
    /// list starts no container: an id not examined yet is shown as such.
    /// A backend that cannot list its images fails the answer: what is
    /// not seen is never shown as gone.
    pub async fn image_list(&self) -> Result<Vec<openseat_types::api::images::ImageInfo>> {
        use openseat_types::api::images::{ImageIdInfo, ImageInfo};
        let store = &self.inner.store;
        let unknown = || "unknown".to_owned();
        let of_row = |row: &ImageRow, used: openseat_store::model::ImageUseCount| ImageIdInfo {
            id: row.image_id.clone(),
            state: match row.state {
                StoredImageState::Usable => ImageState::Usable,
                _ => ImageState::Unusable,
            },
            reason: row.reason.clone(),
            examined: true,
            os: row.os.clone(),
            os_version: row.os_version.clone(),
            arch: row.arch.clone(),
            spaces: used.active_spaces,
            versions: used.versions.saturating_sub(used.active_spaces),
            environments: used.environments,
        };
        let referred = |used: &openseat_store::model::ImageUseCount| {
            used.versions > 0 || used.environments > 0
        };
        let mut out = Vec::new();
        for (backend, found) in self.inner.backends.images_listed().await {
            let found = found?;
            let rows = store.images(&backend).await?;
            if found.is_empty() && rows.is_empty() {
                continue;
            }
            for image in &found {
                let current = match &image.id {
                    Some(id) => {
                        let used = store.image_use(id).await?;
                        let row = rows.iter().find(|r| r.image_id == *id);
                        Some(match row {
                            // Not examined by this process yet, but the
                            // store has its verdict.
                            Some(row) if !image.examined => of_row(row, used),
                            _ => {
                                let platform = image.platform.clone().or_else(|| {
                                    row.map(|r| Platform {
                                        os: r.os.clone(),
                                        os_version: r.os_version.clone(),
                                        arch: r.arch.clone(),
                                        libc: None,
                                    })
                                });
                                ImageIdInfo {
                                    id: id.clone(),
                                    state: if image.state == ImageState::Usable && !image.undecided
                                    {
                                        ImageState::Usable
                                    } else {
                                        ImageState::Unusable
                                    },
                                    reason: image.reason.clone(),
                                    examined: image.examined,
                                    os: platform.as_ref().map_or_else(unknown, |p| p.os.clone()),
                                    os_version: platform
                                        .as_ref()
                                        .map_or_else(unknown, |p| p.os_version.clone()),
                                    arch: platform
                                        .as_ref()
                                        .map_or_else(unknown, |p| p.arch.clone()),
                                    spaces: used.active_spaces,
                                    versions: used.versions.saturating_sub(used.active_spaces),
                                    environments: used.environments,
                                }
                            }
                        })
                    }
                    None => None,
                };
                let mut older = Vec::new();
                for row in rows.iter().filter(|r| {
                    r.name == image.name && Some(r.image_id.as_str()) != image.id.as_deref()
                }) {
                    let used = store.image_use(&row.image_id).await?;
                    if referred(&used) {
                        older.push(of_row(row, used));
                    }
                }
                out.push(ImageInfo {
                    name: image.name.clone(),
                    reference: image.reference.clone(),
                    configured: true,
                    current,
                    older,
                });
            }
            // Names no longer configured, in the order first seen.
            let mut gone: Vec<(String, Vec<ImageIdInfo>)> = Vec::new();
            for row in rows
                .iter()
                .filter(|r| !found.iter().any(|f| f.name == r.name))
            {
                let used = store.image_use(&row.image_id).await?;
                if !referred(&used) {
                    continue;
                }
                match gone.iter_mut().find(|(name, _)| *name == row.name) {
                    Some((_, ids)) => ids.push(of_row(row, used)),
                    None => gone.push((row.name.clone(), vec![of_row(row, used)])),
                }
            }
            out.extend(gone.into_iter().map(|(name, older)| ImageInfo {
                name,
                reference: String::new(),
                configured: false,
                current: None,
                older,
            }));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::config::Interpreter as Configured;

    fn found(name: &str, id: Option<&str>, state: ImageState, python: &[&str]) -> FoundImage {
        FoundImage {
            name: name.into(),
            reference: format!("localhost/{name}:1"),
            id: id.map(str::to_owned),
            platform: Some(Platform {
                os: "debian".into(),
                os_version: "12".into(),
                arch: "x86_64".into(),
                libc: None,
            }),
            state,
            reason: (state != ImageState::Usable).then(|| "the shim does not run".to_owned()),
            interpreters: InterpretersConfig {
                python: python
                    .iter()
                    .map(|v| Configured {
                        version: (*v).into(),
                        path: format!("/usr/bin/python{v}").into(),
                    })
                    .collect(),
                r: Vec::new(),
                rust: Vec::new(),
                elixir: Vec::new(),
            },
            tools: BTreeMap::new(),
            r_platform: None,
            undecided: false,
            notes: Vec::new(),
            problems: Vec::new(),
            examined: true,
        }
    }

    /// The store keeps the interpreters it always had: the toolchains an
    /// image offers are the backend's to know, and change without the image.
    #[test]
    fn the_row_of_an_image_has_no_rust() {
        let without = found("a", Some("id"), ImageState::Usable, &["3.12"]);
        let mut with = without.clone();
        with.interpreters.rust = vec![Configured {
            version: "1.97".into(),
            path: "/opt/rust/bin/cargo".into(),
        }];
        assert_eq!(
            row_of("b", &with, 1).unwrap().interpreters,
            row_of("b", &without, 1).unwrap().interpreters
        );
    }

    /// [4.3-G, C138(10)] A lockfile that names its language without a
    /// version needs an image with that language; an image whose
    /// self-test did not decide is not recorded. Mutation caught: a
    /// language without a version matched by any image.
    #[test]
    fn a_language_without_a_version_needs_an_image_with_it() {
        let image = found("py", Some(&"a".repeat(64)), ImageState::Usable, &["3.12"]);
        let row = row_of("pod", &image, 5).unwrap();
        let python = Needs {
            language: Some("Python"),
            wanted: None,
        };
        let r = Needs {
            language: Some("R"),
            wanted: None,
        };
        let chosen = choose_image(
            "pod",
            None,
            &python,
            std::slice::from_ref(&image),
            std::slice::from_ref(&row),
        )
        .unwrap();
        assert_eq!(chosen.unwrap().name, "py");
        let e = choose_image("pod", None, &r, std::slice::from_ref(&image), &[row]).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{e}");
        assert!(e.message.contains("any version"), "{e}");
        let mut unsure = image;
        unsure.undecided = true;
        assert!(row_of("pod", &unsure, 5).is_none());
    }

    #[test]
    fn rows_keep_the_configured_interpreters() {
        let image = found("py", Some(&"a".repeat(64)), ImageState::Usable, &["3.12"]);
        let row = row_of("pod", &image, 5).unwrap();
        assert_eq!(interpreters_of(&row), image.interpreters);
        let used = use_of(&row);
        assert_eq!(used.id, "a".repeat(64));
        assert_eq!(content_platform(&row).python_versions, vec!["3.12"]);
        assert!(row_of("pod", &found("x", None, ImageState::Unusable, &[]), 5).is_none());
    }
}
