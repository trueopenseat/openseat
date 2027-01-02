//! `cargo xtask site-theme`: whether `dashboard/static/theme.toml` says what the
//! theme's repository holds (FE-35). The tests compare our copies with this
//! record and need no network; this compares the record with its source.

use super::repository;
use super::tools::sha256;
use std::path::Path;
use std::process::{Command, ExitCode};

const RECORD: &str = "dashboard/static/theme.toml";
/// Where the repository is, as the site names it.
const SUBMODULE: &str = "site/themes/site-theme";
/// The theme's directory of the files that it serves.
const SERVED: &str = "static";

pub fn main() -> ExitCode {
    match repository().and_then(|repo| check(&repo)) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(problem) => {
            eprintln!("site-theme: {problem}");
            ExitCode::FAILURE
        }
    }
}

fn check(repo: &Path) -> Result<String, String> {
    let path = repo.join(RECORD);
    let record = std::fs::read_to_string(&path).map_err(|e| format!("{RECORD}: {e}"))?;
    let (commit, files) = read(&record)?;
    let url = git(Command::new("git").current_dir(repo).args([
        "config",
        "--file",
        ".gitmodules",
        "--get",
        &format!("submodule.{SUBMODULE}.url"),
    ]))?;
    let url = String::from_utf8_lossy(&url).trim().to_owned();
    let dir = std::env::temp_dir().join(format!("check-theme-{}", std::process::id()));
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let done = compare(&dir, &url, &commit, &files);
    std::fs::remove_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    done?;
    Ok(format!(
        "{RECORD} says what {url} holds at {commit}: {} files",
        files.len()
    ))
}

/// The commit and the checksums of the record.
fn read(record: &str) -> Result<(String, Vec<(String, String)>), String> {
    let table: toml::Table = record.parse().map_err(|e| format!("{RECORD}: {e}"))?;
    let commit = table.get("commit").and_then(toml::Value::as_str);
    let commit = commit
        .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| format!("{RECORD}: `commit` is not a whole commit"))?;
    let sums = table.get("sha256").and_then(toml::Value::as_table);
    let files: Option<Vec<(String, String)>> = sums
        .into_iter()
        .flatten()
        .map(|(name, sum)| Some((name.clone(), sum.as_str()?.to_owned())))
        .collect();
    match files {
        Some(files) if !files.is_empty() => Ok((commit.to_owned(), files)),
        _ => Err(format!("{RECORD}: `sha256` names no file")),
    }
}

/// Fetches the one commit into `dir`, and compares its files with the sums.
fn compare(dir: &Path, url: &str, commit: &str, files: &[(String, String)]) -> Result<(), String> {
    let here = || {
        let mut git = Command::new("git");
        git.arg("-C").arg(dir).env("GIT_TERMINAL_PROMPT", "0");
        git
    };
    git(here().args(["init", "--quiet"]))?;
    git(here().args(["fetch", "--quiet", "--depth", "1", "--", url, commit]))
        .map_err(|e| format!("the theme at {url} cannot be read, so nothing was compared: {e}"))?;
    let mut problems = Vec::new();
    for (name, sum) in files {
        let bytes = git(here().args(["cat-file", "blob", &format!("{commit}:{SERVED}/{name}")]))?;
        let there = sha256(&bytes);
        if there != *sum {
            problems.push(format!(
                "{name} is {there} in the theme at {commit}, and {sum} in {RECORD}"
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

fn git(command: &mut Command) -> Result<Vec<u8>, String> {
    let output = command
        .output()
        .map_err(|e| format!("cannot start git: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::empty;
    use super::*;

    #[test]
    fn the_record_is_compared_with_the_commit_it_names() {
        let base = empty("theme");
        let theme = base.join("theme");
        std::fs::create_dir_all(theme.join(SERVED)).unwrap();
        std::fs::write(theme.join(SERVED).join("tokens.css"), "one").unwrap();
        let ours = |args: &[&str]| {
            let mut command = Command::new("git");
            command.arg("-C").arg(&theme).args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
            ]);
            String::from_utf8(git(command.args(args)).unwrap()).unwrap()
        };
        ours(&["init", "--quiet"]);
        ours(&["add", "static/tokens.css"]);
        ours(&["commit", "--quiet", "--message", "one"]);
        let commit = ours(&["rev-parse", "HEAD"]).trim().to_owned();
        let url = format!("file://{}", theme.display());
        let with = |case: &str, url: &str, name: &str, text: &str| {
            let dir = base.join(case);
            std::fs::create_dir(&dir).unwrap();
            let files = [(name.to_owned(), sha256(text.as_bytes()))];
            compare(&dir, url, &commit, &files)
        };
        with("same", &url, "tokens.css", "one").unwrap();
        let e = with("changed", &url, "tokens.css", "two").unwrap_err();
        assert!(e.contains("tokens.css is") && e.contains(&commit), "{e}");
        let e = with("missing", &url, "other.css", "one").unwrap_err();
        assert!(e.contains("git failed"), "{e}");
        let e = with("away", &format!("{url}-away"), "tokens.css", "one").unwrap_err();
        assert!(e.contains("nothing was compared"), "{e}");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_record_without_a_commit_or_a_file_is_refused() {
        let commit = "5a0b5c1ff5d8fa989e99252d976bef25cafc405f";
        let good = format!("commit = \"{commit}\"\n[sha256]\n\"a.css\" = \"0\"\n");
        assert_eq!(read(&good).unwrap().1.len(), 1);
        for bad in [
            good.replace(commit, "main"),
            good.replace(commit, "--upload-pack=x"),
            good.replace("\"a.css\" = \"0\"", ""),
            good.replace("\"0\"", "0"),
            String::new(),
        ] {
            assert!(read(&bad).is_err(), "{bad}");
        }
    }
}
