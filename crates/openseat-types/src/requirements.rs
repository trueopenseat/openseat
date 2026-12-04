//! The requirement lines a Python resolution accepts (stage 3b, §4).
//!
//! A bundle without a lockfile names its packages in a file of pip's
//! requirements form. The Hub resolves it with uv in a build sandbox; uv
//! reads options from such a file (`--index-url`, `-r`, `-e`, ...) and
//! takes paths, addresses and version-control references as requirements.
//! None of that may reach the resolution: the index is the operator's, and
//! nothing of the bundle is built or run. This check is made by the
//! converter, again by the Hub before it asks for a resolution, and again
//! by the helper before it starts one.

/// The largest package file read, in bytes.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;

/// The longest requirement line accepted, in bytes.
pub const MAX_LINE: usize = 1024;

/// The fixed name the package file has in a resolution's directory.
pub const FILE_NAME: &str = "requirements.txt";

/// Checks a whole package file: at most [`MAX_FILE_BYTES`], and nothing
/// but requirement lines and comments. Returns the first other line, by
/// number (from 1), with why it is refused.
pub fn check(text: &str) -> Result<(), (usize, String, &'static str)> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err((0, String::new(), "is larger than 256 KiB"));
    }
    check_requirements(text)
}

/// Checks every line: a requirement or a comment. Returns the first other
/// line, by number, with why it is refused.
pub fn check_requirements(text: &str) -> Result<(), (usize, String, &'static str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text
        .split('\n')
        .map(|raw| raw.strip_suffix('\r').unwrap_or(raw))
        .collect();
    for (index, raw) in lines.iter().enumerate() {
        if let Some(why) = line_problem(raw, lines.get(index + 1).copied()) {
            return Err((index + 1, (*raw).to_owned(), why));
        }
    }
    Ok(())
}

/// Only ASCII white space separates words: pip's reading of other space
/// characters is not relied on.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_ascii_whitespace())
}

/// A comment begins with `#` at the start or after white space, as pip
/// reads it.
fn without_comment(line: &str) -> &str {
    let mut previous = ' ';
    for (at, c) in line.char_indices() {
        if c == '#' && previous.is_ascii_whitespace() {
            return &line[..at];
        }
        previous = c;
    }
    line
}

/// Why a line carries a hash: pip-compile's `--generate-hashes` writes
/// `--hash=...` after the requirement, often on continuation lines.
const HASHES: &str = "carries `--hash`: hashes are not accepted, because the Hub pins every \
                      package's hash itself in the lockfile it makes. Leave the hashes out \
                      (pip-compile without `--generate-hashes`)";

fn is_hash(text: &str) -> bool {
    trim(text).starts_with("--hash")
}

/// Why the line `raw` is refused, if it is; `next` is the line after it.
fn line_problem(raw: &str, next: Option<&str>) -> Option<&'static str> {
    if raw.len() > MAX_LINE {
        return Some("is longer than 1024 bytes");
    }
    if raw.chars().any(|c| c.is_control() && c != '\t') {
        return Some("holds a control character");
    }
    let line = trim(without_comment(raw));
    // The two separators are line ends to Python's installers, in a
    // comment too.
    if line.is_ascii() && raw.contains(['\u{2028}', '\u{2029}']) {
        return Some("holds a line separator in a comment");
    }
    if line.is_empty() {
        return None;
    }
    if !line.is_ascii() {
        return Some("holds a character other than ASCII outside a comment");
    }
    if line.contains("--hash") || is_hash(line) {
        return Some(HASHES);
    }
    if let Some(before) = line.strip_suffix('\\') {
        if next.is_some_and(is_hash) || before.contains("--hash") {
            return Some(HASHES);
        }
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
    // pip and uv take an option anywhere on a line: a word that begins
    // with `-` is one, as in `pkg; os_name == "posix" -e .`.
    if line.contains("--")
        || line.contains('$')
        || line
            .split_ascii_whitespace()
            .any(|word| word.starts_with('-'))
    {
        return Some("holds an option");
    }
    if requirement(line) {
        None
    } else {
        Some("is not a requirement such as `name==1.2`")
    }
}

/// The endings of file names of archives and packages, which no
/// requirement's name has. A compression's own suffix counts only after
/// `.tar`: `backports.lzma` is a package.
const ARCHIVE_SUFFIXES: &[&str] = &[
    ".whl",
    ".egg",
    ".zip",
    ".tar",
    ".tgz",
    ".tbz",
    ".tbz2",
    ".txz",
    ".tzst",
    ".tlz",
    ".7z",
    ".rar",
    ".tar.gz",
    ".tar.bz2",
    ".tar.xz",
    ".tar.zst",
    ".tar.lz",
    ".tar.lzma",
    ".tar.z",
];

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
    if ARCHIVE_SUFFIXES.iter().any(|end| lower.ends_with(end)) {
        return false;
    }
    let mut rest = line[name_end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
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
        rest = after.trim_start_matches(|c: char| c.is_ascii_whitespace());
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
            ("pkg==1 --hash=sha256:abc", HASHES),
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

    #[test]
    fn pip_compiles_hashes_are_refused_as_hashes() {
        let text = "fastapi==0.115.0 \\\n    --hash=sha256:abc \\\n    --hash=sha256:def\n";
        assert_eq!(
            check_requirements(text),
            Err((1, "fastapi==0.115.0 \\".to_owned(), HASHES))
        );
        assert_eq!(
            check_requirements("--hash=sha256:abc\n").unwrap_err().2,
            HASHES
        );
        // Another continuation is still named as one.
        assert_eq!(
            check_requirements("fastapi \\\n  ==0.115.0\n")
                .unwrap_err()
                .2,
            "continues on the next line"
        );
    }

    #[test]
    fn only_ascii_outside_comments() {
        assert_eq!(check_requirements("fastapi  # für die API\n"), Ok(()));
        for line in [
            "fаstapi",
            "fastapi==1.0\u{2009}",
            "pkg\u{a0}==1",
            "pkg==1\u{2028}",
        ] {
            assert_eq!(
                check_requirements(line).unwrap_err().2,
                "holds a character other than ASCII outside a comment",
                "{line:?}"
            );
        }
        // A comment needs ASCII white space before it.
        assert!(check_requirements("fastapi\u{a0}# note\n").is_err());
    }

    #[test]
    fn every_archive_suffix_is_no_requirement() {
        for line in [
            "evil-1.0.tar.zst",
            "evil-1.0.tbz",
            "evil-1.0.txz",
            "evil-1.0.tlz",
            "evil-1.0.tar.lz",
            "evil-1.0.tar.lzma",
            "evil-1.0.tar.bz2",
            "evil-1.0.tar.xz",
        ] {
            assert!(check_requirements(line).is_err(), "{line}");
        }
        // A compression's suffix alone is a package's name.
        for line in ["backports.lzma==0.0.14", "some.gz", "a.xz==1"] {
            assert!(check_requirements(line).is_ok(), "{line}");
        }
        // Python's line ends that are no control characters.
        for line in ["fastapi # a\u{2028}--index-url x", "fastapi # a\u{2029}b"] {
            assert!(check_requirements(line).is_err(), "{line:?}");
        }
    }

    /// Lines written to make the resolution read another index, a file of
    /// the bundle or of the host, or build something.
    #[test]
    fn hostile_lines_are_refused() {
        for line in [
            "-i https://evil.example/simple",
            "--index-url=https://evil.example/simple",
            "--extra-index-url https://evil.example/simple",
            "--find-links /tmp",
            "-f https://evil.example/links",
            "--trusted-host evil.example",
            "-c constraints.txt",
            "--constraint=c.txt",
            "-r ../../etc/passwd",
            "--requirement other.txt",
            "-e git+https://evil.example/x.git#egg=x",
            "--editable=.",
            "--no-binary :all:",
            "--only-binary=:none:",
            "--pre",
            " -e .",
            "\t-e .",
            "pkg --install-option=--prefix=/tmp",
            "pkg; os_name == 'posix' -e .",
            "pkg; os_name == 'posix' -r other.txt",
            "pkg>=1,-e",
            "pkg @ file:///etc/passwd",
            "pkg @ ./local",
            "pkg[extra] @ https://evil.example/pkg.whl",
            "git@example.org:owner/repo.git",
            "svn+https://evil.example/repo",
            "hg+http://evil.example/repo",
            "bzr+ssh://evil.example/repo",
            "https://evil.example/pkg-1.0.tar.gz",
            "file:pkg",
            "/abs/path/pkg",
            "../pkg",
            ".",
            "C:\\pkg",
            "pkg==${HOME}",
            "pkg==1\u{0}",
            "pkg\u{1b}[2J",
            "evil-1.0-py3-none-any.whl",
        ] {
            let text = format!("fastapi==0.115.0\n{line}\n");
            assert!(check(&text).is_err(), "accepted: {line:?}");
        }
        assert!(check(&"a\n".repeat(200 * 1024)).is_err(), "over 256 KiB");
        assert_eq!(check("# only a comment\n\n"), Ok(()));
        assert_eq!(check("numpy>=2; python_version >= \"3.10\"\n"), Ok(()));
    }
}
