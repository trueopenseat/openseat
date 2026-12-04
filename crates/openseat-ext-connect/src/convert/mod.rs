//! The Connect converter (design §4): from the contents of a bundle made by
//! Connect's publishing clients to the description of a Hub bundle.
//!
//! A pure function of the archive's file list and the files it reads: no
//! file system, no clock, no network. The Hub checks the description and
//! does the work: it assembles the bundle and, for Python, resolves the
//! package file in a build sandbox.

pub mod manifest;
pub mod modes;
mod paths;
mod project;
mod python;
mod renv;

use manifest::Manifest;
use modes::Language;
use openseat_types::ErrorCode;
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, ReadFile, Refusal};
use openseat_types::id::SpaceName;
use openseat_types::ports::FileEntry;
use openseat_types::project::FILE_NAME as PROJECT_FILE;
use paths::Archive;
use std::collections::BTreeSet;

/// The format's name, as `?format=` gives it.
pub const FORMAT: &str = "connect";

/// The manifest at the root of every Connect bundle.
pub const MANIFEST: &str = "manifest.json";

/// The largest manifest read.
pub const MAX_MANIFEST: u64 = 1024 * 1024;

/// The R lockfile.
pub const RENV_LOCK: &str = "renv.lock";

/// The space name written into the project file by
/// [`ForeignConverter::describe`], which is not told the space. The
/// deployment sets the space's own name when it assembles the bundle;
/// `openseat init` passes its name to [`ConnectConverter::convert`].
pub const PLACEHOLDER_SPACE: &str = "connect-content";

/// The codes of the conversion's refusals: a deployment's errors.
pub mod codes {
    use openseat_types::ErrorCode;

    pub const MANIFEST_INVALID: ErrorCode = ErrorCode::ConnectManifestInvalid;
    pub const MODE_UNSUPPORTED: ErrorCode = ErrorCode::ConnectModeUnsupported;
    pub const REQUIREMENTS_UNSUPPORTED: ErrorCode = ErrorCode::ConnectRequirementsUnsupported;
    pub const LOCKFILE_MISSING: ErrorCode = ErrorCode::ConnectLockfileMissing;
    pub const PACKAGE_SOURCE_UNSUPPORTED: ErrorCode = ErrorCode::ConnectPackageSourceUnsupported;
    /// Given by the Hub when its resolution fails; never by the converter.
    pub const RESOLVE_FAILED: ErrorCode = ErrorCode::ConnectResolveFailed;
}

pub(crate) fn refusal(
    code: ErrorCode,
    message: impl Into<String>,
    detail: Option<String>,
) -> Refusal {
    Refusal {
        code,
        message: message.into(),
        detail,
    }
}

/// A text from the publisher as it may appear in a message or a log line:
/// at most 100 characters, everything but printable ASCII escaped.
pub(crate) fn shown(text: &str) -> String {
    let mut out: String = text
        .chars()
        .take(100)
        .collect::<String>()
        .escape_default()
        .collect();
    if text.chars().count() > 100 {
        out.push('…');
    }
    out
}

/// The converter of Connect bundles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnectConverter {
    static_type: bool,
}

impl ConnectConverter {
    /// A converter for a Hub without the `static` type: finished HTML is
    /// refused as a mode the Hub has no type for.
    pub const fn new() -> Self {
        Self { static_type: false }
    }

    /// Whether the Hub has the `static` type (milestone 3b.2), so that the
    /// `static` mode is described rather than refused.
    #[must_use]
    pub const fn with_static_type(mut self, on: bool) -> Self {
        self.static_type = on;
        self
    }

    /// Describes the conversion, with `space` as the project file's
    /// `[space] name`.
    pub fn convert(
        &self,
        files: &[FileEntry],
        read: ReadFile<'_>,
        space: &SpaceName,
    ) -> Result<Conversion, Refusal> {
        let archive = Archive::list(files)?;
        let manifest = read_manifest(&archive, read)?;
        let target = modes::target(&manifest, &archive, self.static_type)?;
        let mut notes = vec![format!(
            "Connect bundle of mode `{}`: deployed as the content type `{}`",
            manifest.appmode, target.content_type
        )];

        // The files the manifest lists, checked, and those the settings name.
        let mut keep = BTreeSet::new();
        let mut reserved = 0_usize;
        for raw in &manifest.files {
            let path = paths::normalise(raw);
            if let Some(problem) = paths::relative_problem(path) {
                return Err(paths::field_refusal("files", raw, problem));
            }
            if paths::is_reserved(path) {
                // A project's own Hub files, such as `.openseatignore`:
                // left out, not a reason to refuse the bundle.
                reserved += 1;
                continue;
            }
            if !archive.has(path) {
                return Err(refusal(
                    codes::MANIFEST_INVALID,
                    format!(
                        "manifest.json lists `{}` in `files`, and the bundle does not hold it",
                        shown(raw)
                    ),
                    Some("files".to_owned()),
                ));
            }
            keep.insert(path.to_owned());
        }
        if reserved > 0 {
            notes.push(format!(
                "{reserved} listed files with names the Hub reserves (`.openseat…`) were left out"
            ));
        }
        keep.extend(target.needs.iter().cloned());
        keep.insert(MANIFEST.to_owned());

        let mut add_files = Vec::new();
        let mut interpreter = None;
        let lock = match target.language {
            Language::R => {
                if let Some(platform) = &manifest.platform {
                    if !renv::interpreter_version(platform) {
                        return Err(manifest::invalid(
                            "platform",
                            format_args!(
                                "is `{}`, not an R version such as `4.3.3`",
                                shown(platform)
                            ),
                        ));
                    }
                    interpreter = Some(("r".to_owned(), platform.clone()));
                }
                if archive.has(RENV_LOCK) {
                    keep.insert(RENV_LOCK.to_owned());
                    notes.push("the bundle's renv.lock is used as it is".to_owned());
                    Lock::InBundle(RENV_LOCK.to_owned())
                } else if !manifest.packages.is_empty() {
                    let generated = renv::generate(&manifest)?;
                    notes.extend(generated.notes);
                    add_files.push((RENV_LOCK.to_owned(), generated.bytes));
                    Lock::Generated
                } else {
                    return Err(refusal(
                        codes::LOCKFILE_MISSING,
                        "the bundle has no renv.lock and its manifest lists no packages. \
                         Publish from an renv project, or let the client list the packages",
                        None,
                    ));
                }
            }
            Language::Python => {
                let version = manifest
                    .python
                    .as_ref()
                    .and_then(|p| p.version.clone())
                    .ok_or_else(|| manifest::invalid("python.version", "is missing"))?;
                if !renv::interpreter_version(&version) {
                    return Err(manifest::invalid(
                        "python.version",
                        format_args!(
                            "is `{}`, not a Python version such as `3.13.1`",
                            shown(&version)
                        ),
                    ));
                }
                let supplied = python::supplied_by_connect(target.content_type);
                let (package_file, add_requirements) =
                    python::package_file(&manifest, &archive, read, supplied)?;
                keep.insert(package_file.clone());
                if !add_requirements.is_empty() {
                    notes.push(format!(
                        "{package_file} does not list {}, which Connect supplies itself and \
                         the content type `{}` needs: {} added, unpinned, to the packages \
                         whose versions are chosen",
                        add_requirements.join(", "),
                        target.content_type,
                        if add_requirements.len() == 1 {
                            "it is"
                        } else {
                            "they are"
                        },
                    ));
                }
                for lockfile in python::LOCKFILES {
                    if archive.has(lockfile) {
                        keep.remove(*lockfile);
                        notes.push(format!(
                            "the bundle's {lockfile} is not kept: the versions come from \
                             {package_file}"
                        ));
                    }
                }
                interpreter = Some(("python".to_owned(), version.clone()));
                Lock::ReusePythonOrResolve {
                    package_file,
                    python: version,
                    add_requirements,
                }
            }
            Language::Neither => Lock::None,
        };

        if target.content_type == modes::STATIC_TYPE {
            notes.extend(static_notes(&manifest, &target.settings, &keep));
        }

        // A generated file wins; the Hub notes the replacement in the log.
        keep.remove(PROJECT_FILE);
        let project = project::write(
            space,
            target.content_type,
            &target.settings,
            interpreter.as_ref(),
        )?;
        add_files.insert(0, (PROJECT_FILE.to_owned(), project));

        let left_out = archive
            .paths()
            .filter(|p| !keep.contains(*p) && *p != PROJECT_FILE)
            .filter(|p| !python::LOCKFILES.contains(p) || target.language != Language::Python)
            .count();
        if left_out > 0 {
            notes.push(format!(
                "{left_out} files of the archive are not listed in manifest.json and are left out"
            ));
        }
        notes.extend(manifest.ignored);

        Ok(Conversion {
            content_type: target.content_type.to_owned(),
            type_settings: target.settings,
            interpreter,
            add_files,
            keep_files: keep.into_iter().collect(),
            lock,
            notes,
        })
    }
}

impl ForeignConverter for ConnectConverter {
    fn format(&self) -> &str {
        FORMAT
    }

    fn describe(&self, files: &[FileEntry], read: ReadFile<'_>) -> Result<Conversion, Refusal> {
        let space: SpaceName = PLACEHOLDER_SPACE
            .parse()
            .expect("the placeholder is a valid space name");
        self.convert(files, read, &space)
    }
}

/// What a publisher of finished pages should know: what is served beyond
/// the pages, and what is not.
fn static_notes(
    manifest: &Manifest,
    settings: &std::collections::BTreeMap<String, String>,
    keep: &BTreeSet<String>,
) -> Vec<String> {
    let mut notes = Vec::new();
    let directory = settings.get("directory").map_or(".", String::as_str);
    if directory == "." {
        notes.push(format!(
            "every file of the bundle is served at the space's address, {MANIFEST} and the \
             generated {PROJECT_FILE} included"
        ));
    } else {
        let prefix = format!("{directory}/");
        let outside = keep
            .iter()
            .filter(|p| !p.starts_with(&prefix) && p.as_str() != MANIFEST)
            .count();
        if outside > 0 {
            notes.push(format!(
                "only the files below `{directory}` are served; {outside} listed files \
                 outside it are kept in the bundle and not served"
            ));
        }
    }
    if manifest.platform.is_some() || manifest.python.is_some() || !manifest.packages.is_empty() {
        notes.push(
            "the manifest's R or Python version and packages are not used: finished pages \
             are served as they are, without an interpreter"
                .to_owned(),
        );
    }
    notes
}

fn read_manifest(archive: &Archive<'_>, read: ReadFile<'_>) -> Result<Manifest, Refusal> {
    let Some(size) = archive.size(MANIFEST) else {
        return Err(refusal(
            codes::MANIFEST_INVALID,
            "the bundle has no manifest.json at its top. Publish with Posit Connect's clients, \
             or with `openseat deploy`",
            Some(MANIFEST.to_owned()),
        ));
    };
    if size > MAX_MANIFEST {
        return Err(refusal(
            codes::MANIFEST_INVALID,
            "manifest.json is larger than 1 MiB",
            Some(MANIFEST.to_owned()),
        ));
    }
    let bytes = archive.read(read, MANIFEST, MAX_MANIFEST).ok_or_else(|| {
        refusal(
            codes::MANIFEST_INVALID,
            "manifest.json cannot be read, or is larger than 1 MiB",
            Some(MANIFEST.to_owned()),
        )
    })?;
    Manifest::parse(&bytes)
}
