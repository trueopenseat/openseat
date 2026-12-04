//! The Python package file: which one, and that it holds only requirement
//! lines. A bundle without a lockfile gets one from the Hub, which resolves
//! the package file with uv in a build sandbox (C6); the check here keeps
//! everything but plain requirements out of that resolution.

use super::manifest::{Manifest, invalid};
use super::paths::{Archive, normalise, setting_path_problem};
use super::{Refusal, codes, refusal, shown};

/// The largest package file read.
pub(crate) const MAX_PACKAGE_FILE: u64 = 256 * 1024;

/// The longest requirement line accepted.
const MAX_LINE: usize = 1024;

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
    if let Err((number, line, why)) = check_requirements(text) {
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

/// Checks every line: a requirement or a comment. Returns the first other
/// line, by number, with why it is refused.
pub(crate) fn check_requirements(text: &str) -> Result<(), (usize, String, &'static str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (index, raw) in text.split('\n').enumerate() {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(why) = line_problem(raw) {
            return Err((index + 1, raw.to_owned(), why));
        }
    }
    Ok(())
}

/// A comment begins with `#` at the start or after white space, as pip
/// reads it.
fn without_comment(line: &str) -> &str {
    let mut previous = ' ';
    for (at, c) in line.char_indices() {
        if c == '#' && previous.is_whitespace() {
            return &line[..at];
        }
        previous = c;
    }
    line
}

fn line_problem(raw: &str) -> Option<&'static str> {
    if raw.len() > MAX_LINE {
        return Some("is longer than 1024 bytes");
    }
    if raw.chars().any(|c| c.is_control() && c != '\t') {
        return Some("holds a control character");
    }
    let line = without_comment(raw).trim();
    if line.is_empty() {
        return None;
    }
    if line.ends_with('\\') {
        return Some("continues on the next line");
    }
    if line.starts_with('-') {
        return Some("is an option line");
    }
    if line.contains("://") || line.starts_with("file:") || line.starts_with("git+") {
        return Some("is an address");
    }
    if line.contains('@') {
        return Some("is a direct reference");
    }
    if line.starts_with('.') || line.contains('/') || line.contains('\\') {
        return Some("is a path");
    }
    if line.contains("--") || line.contains('$') {
        return Some("holds an option");
    }
    if requirement(line) {
        None
    } else {
        Some("is not a requirement such as `name==1.2`")
    }
}

/// Whether a line is `name[extras] specifiers ; markers`.
fn requirement(line: &str) -> bool {
    let name_end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)))
        .unwrap_or(line.len());
    let name = &line[..name_end];
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return false;
    }
    // A file name of an archive is a path to the installers, which would
    // build it: `evil-1.0.tar.gz`, `x-1.0-py3-none-any.whl`.
    let lower = name.to_ascii_lowercase();
    if [".whl", ".zip", ".tar", ".tgz", ".gz", ".bz2", ".xz", ".egg"]
        .iter()
        .any(|end| lower.ends_with(end))
    {
        return false;
    }
    let mut rest = line[name_end..].trim_start();
    if let Some(after) = rest.strip_prefix('[') {
        let Some((extras, after)) = after.split_once(']') else {
            return false;
        };
        let names_ok = extras.split(',').map(str::trim).all(|e| {
            !e.is_empty()
                && e.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        });
        if !names_ok {
            return false;
        }
        rest = after.trim_start();
    }
    let (specifiers, markers) = match rest.split_once(';') {
        Some((s, m)) => (s, Some(m)),
        None => (rest, None),
    };
    specifiers_ok(specifiers) && markers.is_none_or(markers_ok)
}

fn specifiers_ok(text: &str) -> bool {
    let mut text = text.trim();
    if let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        text = inner.trim();
    }
    if text.is_empty() {
        return true;
    }
    text.split(',').all(|one| {
        let one = one.trim();
        let Some(version) = ["===", "==", "!=", "<=", ">=", "~=", "<", ">"]
            .iter()
            .find_map(|op| one.strip_prefix(op))
        else {
            return false;
        };
        let version = version.trim();
        !version.is_empty()
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".*+!_-".contains(c))
    })
}

fn markers_ok(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " _.'\"<>=!~(),-".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirement_lines_and_comments_pass() {
        let text = "\u{feff}# made by pip freeze\r\nfastapi==0.115.0\r\n\nuvicorn[standard] >= 0.30, <1  # the server\n\
                    numpy; python_version >= \"3.10\"\nshiny\npandas (>=2.0)\nzope.interface~=7.0\n\
                    torch==2.5.1+cpu\n";
        assert_eq!(check_requirements(text), Ok(()));
    }

    #[test]
    fn a_file_name_of_an_archive_is_no_requirement() {
        for line in [
            "evil-1.0.tar.gz",
            "x-1.0-py3-none-any.whl",
            "pkg.ZIP",
            "old.egg",
            "a.tgz",
        ] {
            assert!(check_requirements(line).is_err(), "{line}");
        }
        assert!(check_requirements("zipp==3.20\ntargz>=1\n").is_ok());
    }

    #[test]
    fn everything_else_is_refused_with_its_line() {
        for (line, why) in [
            ("-r other.txt", "is an option line"),
            (
                "--index-url https://example.org/simple",
                "is an option line",
            ),
            ("-e .", "is an option line"),
            ("--extra-index-url=https://example.org", "is an option line"),
            ("file:///etc/passwd", "is an address"),
            ("git+https://example.org/repo.git", "is an address"),
            ("pkg @ https://example.org/pkg.whl", "is an address"),
            ("pkg @ git+ssh://example.org/pkg", "is an address"),
            ("pkg@ file.whl", "is a direct reference"),
            ("./local/pkg", "is a path"),
            ("pkg.whl/", "is a path"),
            ("pkg==1 --hash=sha256:abc", "holds an option"),
            ("pkg==1 \\", "continues on the next line"),
            ("pkg==${VERSION}", "holds an option"),
            ("[project]", "is not a requirement such as `name==1.2`"),
            ("version = 1", "is not a requirement such as `name==1.2`"),
            ("pkg=1", "is not a requirement such as `name==1.2`"),
            (
                "pkg; os_name == 'posix' or `id`",
                "is not a requirement such as `name==1.2`",
            ),
        ] {
            let text = format!("fastapi\n{line}\n");
            assert_eq!(
                check_requirements(&text),
                Err((2, line.to_owned(), why)),
                "{line}"
            );
        }
        assert_eq!(
            check_requirements(&"a".repeat(2000)).unwrap_err().2,
            "is longer than 1024 bytes"
        );
        assert_eq!(
            check_requirements("pkg\u{7}").unwrap_err().2,
            "holds a control character"
        );
    }
}
