//! The Python package file: which one, and that it holds only requirement
//! lines. A bundle without a lockfile gets one from the Hub, which resolves
//! the package file with uv in a build sandbox (C6); the check
//! (`openseat_types::requirements`) keeps everything but plain
//! requirements out of that resolution.

use super::manifest::{Manifest, invalid};
use super::paths::{Archive, normalise, setting_path_problem};
use super::{Refusal, codes, refusal, shown};

/// The largest package file read.
pub(crate) const MAX_PACKAGE_FILE: u64 = openseat_types::requirements::MAX_FILE_BYTES;

/// The package file used when the manifest names none.
pub(crate) const DEFAULT_PACKAGE_FILE: &str = "requirements.txt";

/// Python lockfiles a Connect bundle may carry, which the Hub does not
/// keep: a content type would prefer them to the generated one.
pub(crate) const LOCKFILES: &[&str] = &["uv.lock", "pylock.toml"];

fn unsupported(message: String, detail: Option<String>) -> Refusal {
    refusal(codes::REQUIREMENTS_UNSUPPORTED, message, detail)
}

/// The package file's path, checked: named by the manifest or the default,
/// in requirements form, present, and holding only requirement lines.
pub(crate) fn package_file(
    m: &Manifest,
    archive: &Archive<'_>,
    read: openseat_types::foreign::ReadFile<'_>,
) -> Result<String, Refusal> {
    const FIELD: &str = "python.package_manager.package_file";
    let python = m.python.clone().unwrap_or_default();
    match python.package_manager.as_deref() {
        None | Some("pip" | "uv") => {}
        Some(other) => {
            return Err(unsupported(
                format!(
                    "the bundle's package manager is `{}`; the Hub needs a requirements.txt \
                     that lists the packages. Publish with pip's requirements.txt",
                    shown(other)
                ),
                Some("python.package_manager.name".to_owned()),
            ));
        }
    }
    let raw = python
        .package_file
        .unwrap_or_else(|| DEFAULT_PACKAGE_FILE.to_owned());
    let path = normalise(&raw).to_owned();
    if let Some(problem) = setting_path_problem(&path) {
        return Err(invalid(FIELD, format_args!("{problem}: `{}`", shown(&raw))));
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    if name == "pyproject.toml" || LOCKFILES.contains(&name) {
        return Err(unsupported(
            format!(
                "the bundle names `{}` as its package file; the Hub needs a requirements.txt \
                 that lists the packages",
                shown(&raw)
            ),
            Some(FIELD.to_owned()),
        ));
    }
    if !archive.has(&path) {
        return Err(unsupported(
            format!(
                "the bundle has no `{}`; the Hub needs a requirements.txt that lists the \
                 packages",
                shown(&raw)
            ),
            Some(FIELD.to_owned()),
        ));
    }
    let bytes = archive.read(read, &path, MAX_PACKAGE_FILE).ok_or_else(|| {
        unsupported(
            format!(
                "`{}` is larger than {} KiB or cannot be read",
                shown(&path),
                MAX_PACKAGE_FILE / 1024
            ),
            Some(path.clone()),
        )
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        unsupported(
            format!("`{}` is not UTF-8 text", shown(&path)),
            Some(path.clone()),
        )
    })?;
    if let Err((number, line, why)) = openseat_types::requirements::check_requirements(text) {
        return Err(unsupported(
            format!(
                "{} line {number} {why}: `{}`. The Hub accepts only requirement lines such as \
                 `fastapi==0.115.0`, and comments; the package index is the server's",
                shown(&path),
                shown(&line)
            ),
            Some(shown(&line)),
        ));
    }
    Ok(path)
}
