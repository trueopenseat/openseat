//! `openseat init`: finds out what a project directory holds and writes
//! `openseat.toml` (core §5).

use super::Ctx;
use crate::bundle::{self, Kind, Tree};
use crate::output::{self, Failure, Result};
use openseat_types::api::Method;
use openseat_types::api::content_types::{
    self, DetectFile, DetectMatch, DetectRequest, DetectResponse, MAX_DETECT_CONTENT_BYTES,
    MAX_DETECT_FILES,
};
use openseat_types::id::SpaceName;
use openseat_types::project::{self, AccessTable, ProjectFile, RuntimeTable, SpaceTable};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(clap::Args)]
pub struct InitArgs {
    /// The project directory.
    #[arg(default_value = ".")]
    dir: PathBuf,
    /// The content type; written without asking the server.
    #[arg(long = "type", value_name = "NAME")]
    content_type: Option<String>,
    /// The space's name; by default the directory's name.
    #[arg(long)]
    name: Option<String>,
    /// The space's title.
    #[arg(long)]
    title: Option<String>,
    /// Replace an existing openseat.toml.
    #[arg(long)]
    force: bool,
    /// Answer yes to the offer to produce a lockfile with uv.
    #[arg(short, long)]
    yes: bool,
}

/// The most text of one file sent for detection: the server's default for
/// what a content type may read.
const MAX_CONTENT_FILE: u64 = 1024 * 1024;

/// The files a content type may want to read, most useful first.
const CONTENT_FILES: &[&str] = &[
    project::FILE_NAME,
    "uv.lock",
    "pylock.toml",
    "renv.lock",
    "requirements.txt",
    "pyproject.toml",
    "manifest.json",
    "DESCRIPTION",
    ".python-version",
    "_quarto.yml",
];

/// The lockfiles a Python type accepts.
const PYTHON_LOCKFILES: &[&str] = &["uv.lock", "pylock.toml"];

/// What uv is asked to do with a `requirements.txt`.
pub const UV_COMPILE: &[&str] = &[
    "pip",
    "compile",
    "requirements.txt",
    "--universal",
    "--generate-hashes",
    "-o",
    "pylock.toml",
    "--format",
    "pylock.toml",
];

/// Builds the detect request: the file list, nearest the root first when
/// there are too many, and the text of the small files a type may read.
pub fn detect_request(tree: &Tree) -> DetectRequest {
    let mut entries: Vec<_> = tree.entries.iter().collect();
    if entries.len() > MAX_DETECT_FILES {
        entries.sort_by_key(|e| (e.rel.matches('/').count(), e.rel.clone()));
        entries.truncate(MAX_DETECT_FILES);
        entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    }
    let files = entries
        .iter()
        .map(|e| DetectFile {
            path: e.rel.clone(),
            size: match e.kind {
                Kind::File { size } => size,
                Kind::Link { .. } => 0,
            },
            mode: e.mode,
        })
        .collect();

    // Named files first, then source files at the root, which may be entry
    // points.
    let is_source = |rel: &str| {
        !rel.contains('/')
            && [".py", ".R", ".r"]
                .iter()
                .any(|suffix| rel.ends_with(suffix))
    };
    let wanted = CONTENT_FILES.iter().copied().map(str::to_owned).chain(
        tree.entries
            .iter()
            .filter(|e| is_source(&e.rel))
            .map(|e| e.rel.clone()),
    );
    let mut contents = BTreeMap::new();
    let mut used = 0;
    for rel in wanted {
        let Some(entry) = tree.entries.iter().find(|e| e.rel == rel) else {
            continue;
        };
        let Kind::File { size } = entry.kind else {
            continue;
        };
        let cost = rel.len() + size as usize;
        if size > MAX_CONTENT_FILE || used + cost > MAX_DETECT_CONTENT_BYTES {
            continue;
        }
        // A file that is not UTF-8 is not sent.
        if let Ok(text) = std::fs::read_to_string(&entry.path) {
            // The file may have grown since it was listed.
            if used + rel.len() + text.len() <= MAX_DETECT_CONTENT_BYTES {
                used += rel.len() + text.len();
                contents.insert(rel, text);
            }
        }
    }
    DetectRequest { files, contents }
}

/// What the files of other tools say about the project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Foreign {
    /// The content type a Connect `manifest.json` names.
    pub content_type: Option<String>,
    /// The entry point a Connect `manifest.json` names, as written there.
    pub entrypoint: Option<String>,
    pub python: Option<String>,
    pub r: Option<String>,
    /// What was read, for a person.
    pub notes: Vec<String>,
}

/// `4.3.1` as `4.3`: a constraint that the patch releases of the same line
/// satisfy. `None` for a text that is not a version.
fn minor_version(version: &str) -> Option<String> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let number = |s: &str| !s.is_empty() && s.len() <= 4 && s.bytes().all(|b| b.is_ascii_digit());
    (number(major) && number(minor)).then(|| format!("{major}.{minor}"))
}

fn connect_type(appmode: &str) -> Option<&'static str> {
    Some(match appmode {
        "shiny" => "shiny-r",
        "api" => "plumber",
        "python-shiny" => "shiny-python",
        "python-fastapi" => "fastapi",
        "python-streamlit" => "streamlit",
        "quarto-static" => "quarto",
        "rmd-static" => "rmarkdown",
        "static" => "static",
        _ => return None,
    })
}

/// The names of the packages a `requirements.txt` lists, in lower case.
pub fn requirement_names(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty() && !line.starts_with('-'))
        .filter_map(|line| {
            let name: String = line
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            (!name.is_empty()).then(|| name.to_ascii_lowercase().replace('_', "-"))
        })
        .collect()
}

/// Reads `manifest.json`, `renv.lock`, `requirements.txt` and
/// `.python-version` of a project directory, where they exist.
pub fn read_foreign(dir: &Path) -> Foreign {
    let mut foreign = Foreign::default();
    let read = |name: &str| {
        let path = dir.join(name);
        let small = std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 16 << 20);
        small.then(|| std::fs::read_to_string(path).ok()).flatten()
    };
    let json =
        |name: &str| read(name).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let text_at = |value: &serde_json::Value, pointer: &str| {
        value
            .pointer(pointer)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };

    if let Some(manifest) = json("manifest.json") {
        // Only a manifest of Connect's publishing tools has an `appmode`.
        if let Some(appmode) = text_at(&manifest, "/metadata/appmode") {
            foreign.content_type = connect_type(&appmode).map(str::to_owned);
            foreign.entrypoint =
                text_at(&manifest, "/metadata/entrypoint").filter(|e| !e.is_empty());
            foreign.python = text_at(&manifest, "/python/version").and_then(|v| minor_version(&v));
            // `platform` is the R version the content was published with.
            foreign.r = text_at(&manifest, "/platform").and_then(|v| minor_version(&v));
            foreign.notes.push(format!(
                "manifest.json: a Connect manifest with appmode `{}`",
                output::clean(&appmode)
            ));
        }
    }
    if let Some(lock) = json("renv.lock")
        && let Some(r) = text_at(&lock, "/R/Version").and_then(|v| minor_version(&v))
    {
        foreign.notes.push(format!("renv.lock: R {r}"));
        foreign.r = Some(r);
    }
    if let Some(version) = read(".python-version").and_then(|v| minor_version(&v)) {
        foreign
            .notes
            .push(format!(".python-version: Python {version}"));
        foreign.python = Some(version);
    }
    if let Some(requirements) = read("requirements.txt") {
        let names = requirement_names(&requirements);
        foreign
            .notes
            .push(format!("requirements.txt: {} packages", names.len()));
        if foreign.content_type.is_none() {
            // Most specific first: a Shiny or Streamlit project may list
            // FastAPI as well.
            foreign.content_type = [
                ("streamlit", "streamlit"),
                ("shiny", "shiny-python"),
                ("fastapi", "fastapi"),
            ]
            .iter()
            .find(|(package, _)| names.iter().any(|n| n == package))
            .map(|(_, content_type)| (*content_type).to_owned());
        }
    }
    foreign
}

/// Whether a value may be written as a type setting: one line of plain
/// characters. Anything else is left for the publisher to write.
fn plain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':'))
        && !value.starts_with('/')
        && !value.split('/').any(|part| part == "..")
}

/// The `[runtime]` table for a type, from what the foreign files and the
/// directory say. Only what is known is written; the type's defaults cover
/// the rest.
pub fn runtime_for(content_type: &str, foreign: &Foreign, tree: &Tree) -> RuntimeTable {
    let mut runtime = RuntimeTable::new();
    let module = |entry: &str| {
        // Connect writes `app.py`, `app` or `app:app`; these types want
        // `module:object`.
        let entry = entry.strip_suffix(".py").unwrap_or(entry).replace('/', ".");
        if entry.contains(':') {
            entry
        } else {
            format!("{entry}:app")
        }
    };
    let first = |candidates: &[&str]| {
        candidates
            .iter()
            .find(|name| tree.has(name))
            .map(|name| (*name).to_owned())
    };
    let entrypoint = match content_type {
        "fastapi" | "shiny-python" => foreign
            .entrypoint
            .as_deref()
            .map(module)
            .or_else(|| first(&["main.py", "app.py"]).map(|file| module(&file))),
        "streamlit" => foreign
            .entrypoint
            .as_deref()
            .map(|e| {
                if e.ends_with(".py") {
                    e.to_owned()
                } else {
                    format!("{e}.py")
                }
            })
            .or_else(|| first(&["app.py", "streamlit_app.py", "main.py"])),
        _ => None,
    };
    if let Some(entrypoint) = entrypoint.filter(|e| plain(e)) {
        runtime.insert("entrypoint".to_owned(), entrypoint);
    }
    let (key, version) = match content_type {
        "shiny-r" | "plumber" | "script-r" | "rmarkdown" => ("r", &foreign.r),
        "fastapi" | "shiny-python" | "streamlit" | "script-python" => ("python", &foreign.python),
        // A Quarto document runs R or Python, by the lockfile beside it.
        "quarto" if tree.has("renv.lock") => ("r", &foreign.r),
        "quarto" if PYTHON_LOCKFILES.iter().any(|lock| tree.has(lock)) => {
            ("python", &foreign.python)
        }
        _ => return runtime,
    };
    if let Some(version) = version {
        runtime.insert(key.to_owned(), version.clone());
    }
    runtime
}

/// A space name from a directory name: lower case, other characters as
/// hyphens. `None` when nothing usable is left.
pub fn name_from_dir(dir: &Path) -> Option<SpaceName> {
    let raw = dir.canonicalize().ok()?.file_name()?.to_str()?.to_owned();
    let mut name = String::new();
    for c in raw.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            name.push(c);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    let name = name.trim_matches('-');
    let name = name.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-');
    let name: String = name.chars().take(SpaceName::MAX_LEN).collect();
    let name: SpaceName = name.trim_end_matches('-').parse().ok()?;
    (!name.is_reserved()).then_some(name)
}

fn uv_installed() -> bool {
    Command::new("uv")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Asks the server which types fit. The inner error says why no server
/// could be asked.
fn detect(ctx: &Ctx, tree: &Tree) -> Result<std::result::Result<DetectResponse, Failure>> {
    let client = match ctx.client() {
        Ok(client) => client,
        Err(failure @ (Failure::NotSignedIn(_) | Failure::Unreachable(_))) => {
            return Ok(Err(failure));
        }
        Err(other) => return Err(other),
    };
    if !client.signed_in() {
        return Ok(Err(Failure::NotSignedIn(format!(
            "not signed in to {}",
            client.server
        ))));
    }
    let response: DetectResponse = client.call(
        Method::Post,
        content_types::DETECT.path,
        &detect_request(tree),
        None,
    )?;
    // The order is the server's promise; it is not relied on.
    Ok(Ok(DetectResponse::sorted(response.matches)))
}

/// Chooses among the matches: the best one, and when several are equally
/// good, the one a Connect manifest names, or the one the publisher picks.
fn choose(matches: &[DetectMatch], foreign: &Foreign, json: bool) -> Result<Option<String>> {
    let Some(best) = matches.first() else {
        return Ok(None);
    };
    let equal: Vec<&DetectMatch> = matches
        .iter()
        .filter(|m| m.priority == best.priority)
        .collect();
    if equal.len() == 1 {
        return Ok(Some(best.content_type.clone()));
    }
    if let Some(hint) = &foreign.content_type
        && equal.iter().any(|m| &m.content_type == hint)
    {
        return Ok(Some(hint.clone()));
    }
    let names: Vec<&str> = equal.iter().map(|m| m.content_type.as_str()).collect();
    let tie = || {
        Failure::usage(format!(
            "{} fit equally well; choose one with `openseat init --type <name>`",
            output::clean(&names.join(" and "))
        ))
    };
    if json {
        return Err(tie());
    }
    eprintln!("Several types fit equally well:");
    for (i, m) in equal.iter().enumerate() {
        eprintln!("  {}. {}", i + 1, output::clean(&m.content_type));
    }
    eprint!("Which one? [1-{}] ", equal.len());
    let _ = std::io::stderr().flush();
    let picked = output::read_line()
        .and_then(|line| line.trim().parse::<usize>().ok())
        .filter(|n| (1..=equal.len()).contains(n))
        .ok_or_else(tie)?;
    Ok(Some(equal[picked - 1].content_type.clone()))
}

/// What `init` did about a Python lockfile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Lockfile {
    /// Nothing to do: one exists, or the type needs none of these.
    NotNeeded,
    Written,
    Declined,
    UvMissing,
}

fn offer_lockfile(dir: &Path, yes: bool, json: bool) -> Result<Lockfile> {
    let command = format!("uv {}", UV_COMPILE.join(" "));
    if !uv_installed() {
        eprintln!(
            "requirements.txt is not a lockfile, and a deployment needs one. Install uv \
             (https://docs.astral.sh/uv/) and run, in the project directory:\n  {command}"
        );
        return Ok(Lockfile::UvMissing);
    }
    eprintln!("requirements.txt is not a lockfile, and a deployment needs one.");
    // With `--json` nobody is there to answer.
    if !yes && (json || !output::confirm(&format!("Run `{command}` now?"))) {
        eprintln!("To write the lockfile later, run in the project directory:\n  {command}");
        return Ok(Lockfile::Declined);
    }
    let status = Command::new("uv")
        .args(UV_COMPILE)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        // uv prints the lockfile's content as well; only its messages matter.
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| Failure::usage(format!("uv could not be run: {e}")))?;
    if !status.success() {
        return Err(Failure::usage(format!(
            "`{command}` failed; see its message above. openseat.toml is written; run the command again when the problem is solved."
        )));
    }
    Ok(Lockfile::Written)
}

pub fn init(ctx: &Ctx, args: InitArgs) -> Result<()> {
    let dir = &args.dir;
    if !dir.is_dir() {
        return Err(Failure::usage(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let path = dir.join(project::FILE_NAME);
    if path.symlink_metadata().is_ok() && !args.force {
        return Err(Failure::usage(format!(
            "{} exists already; it is not replaced without `--force`",
            path.display()
        )));
    }
    let name: SpaceName = match &args.name {
        Some(name) => name
            .parse()
            .map_err(|e: openseat_types::id::InvalidId| Failure::usage(e.0))?,
        None => name_from_dir(dir).ok_or_else(|| {
            Failure::usage(
                "the directory's name cannot be a space name; give one with `--name <name>`",
            )
        })?,
    };
    if name.is_reserved() {
        return Err(Failure::usage(format!(
            "`{name}` is a reserved name; give another with `--name <name>`"
        )));
    }

    let tree = bundle::walk(dir)?;
    let foreign = read_foreign(dir);
    let mut matches = Vec::new();
    let content_type = match &args.content_type {
        Some(content_type) => content_type.clone(),
        None => match detect(ctx, &tree)? {
            Ok(response) => {
                matches = response.matches;
                if !ctx.out.json && !matches.is_empty() {
                    println!("Detected:");
                    for m in &matches {
                        println!(
                            "  {}: {}",
                            output::clean(&m.content_type),
                            output::clean(&m.reason)
                        );
                    }
                }
                match choose(&matches, &foreign, ctx.out.json)?.or(foreign.content_type.clone()) {
                    Some(content_type) => content_type,
                    None => {
                        return Err(Failure::usage(
                            "no installed content type fits this directory. A Python project needs a uv.lock or pylock.toml, an R project a renv.lock. \
                             See the types with `openseat content-types list` and choose one with `openseat init --type <name>`.",
                        ));
                    }
                }
            }
            Err(why) => match &foreign.content_type {
                Some(content_type) => {
                    eprintln!(
                        "The server was not asked ({}); the type is taken from the project's own files.",
                        match &why {
                            Failure::NotSignedIn(m) | Failure::Unreachable(m) => m.as_str(),
                            _ => "it could not be reached",
                        }
                    );
                    content_type.clone()
                }
                None => {
                    ctx.out.failure(&why);
                    return Err(Failure::usage(
                        "detection asks the server. Sign in with `openseat login`, or name the type: `openseat init --type <name>`.",
                    ));
                }
            },
        },
    };
    if content_type.trim().is_empty() {
        return Err(Failure::usage("the type is empty"));
    }

    let file = ProjectFile {
        schema_version: project::SCHEMA_VERSION,
        space: SpaceTable {
            name,
            content_type: content_type.clone(),
            title: args.title.clone(),
        },
        runtime: runtime_for(&content_type, &foreign, &tree),
        capacity: Default::default(),
        session: Default::default(),
        launch: Default::default(),
        job: Default::default(),
        resources: Default::default(),
        retention: Default::default(),
        compat: Default::default(),
        access: AccessTable::default(),
        params: Default::default(),
        variants: Default::default(),
        backend: Default::default(),
    };
    let text = file.to_toml();
    // What is written must be what a deployment reads.
    ProjectFile::parse(&text)?;
    std::fs::write(&path, &text)
        .map_err(|e| Failure::usage(format!("cannot write {}: {e}", path.display())))?;

    let is_r = matches!(
        content_type.as_str(),
        "shiny-r" | "plumber" | "script-r" | "rmarkdown"
    );
    // A shell script has no environment, and a Quarto document needs one
    // only if it runs code.
    let no_lock = matches!(content_type.as_str(), "script-bash" | "quarto" | "static");
    // A script is deployed and then run; a document is rendered by its
    // deployment.
    let is_script = content_type.starts_with("script-");
    let has_lock = PYTHON_LOCKFILES.iter().any(|l| dir.join(l).is_file());
    let lockfile = if !is_r && !no_lock && !has_lock && dir.join("requirements.txt").is_file() {
        offer_lockfile(dir, args.yes, ctx.out.json)?
    } else {
        Lockfile::NotNeeded
    };

    let summary = serde_json::json!({
        "path": path.display().to_string(),
        "project": file,
        "matches": matches,
        "lockfile": lockfile,
    });
    ctx.out.emit(&summary, || {
        for note in &foreign.notes {
            println!("Read {note}");
        }
        println!(
            "Wrote {} for space `{}` of type `{}`.",
            path.display(),
            file.space.name,
            output::clean(&content_type)
        );
        for (key, value) in &file.runtime {
            println!("  {key} = {value}");
        }
        if lockfile == Lockfile::Written {
            println!("Wrote pylock.toml from requirements.txt.");
        }
        if is_r && !dir.join("renv.lock").is_file() {
            println!("There is no renv.lock yet; write one in R with `renv::snapshot()`.");
        }
        if is_script {
            println!("Deploy with `openseat deploy`, then start a run with `openseat run`.");
        } else {
            println!("Deploy with `openseat deploy`.");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn requirement_names_ignore_versions_options_and_comments() {
        let names = requirement_names(
            "# web\nFastAPI>=0.110\nuvicorn[standard]==0.30 ; python_version > '3.8'\n-r other.txt\n--index-url https://x\ntyping_extensions\n\n",
        );
        assert_eq!(names, ["fastapi", "uvicorn", "typing-extensions"]);
    }

    #[test]
    fn a_version_is_cut_to_its_minor_line() {
        assert_eq!(minor_version("4.3.1").as_deref(), Some("4.3"));
        assert_eq!(minor_version("3.12\n").as_deref(), Some("3.12"));
        assert_eq!(minor_version("3"), None);
        assert_eq!(minor_version("pypy3.10"), None);
        assert_eq!(minor_version("3.x"), None);
    }

    #[test]
    fn a_directory_name_becomes_a_space_name() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let path = dir.path().join(name);
            fs::create_dir(&path).unwrap();
            name_from_dir(&path).map(|n| n.to_string())
        };
        assert_eq!(
            make("Sales Dashboard_v2").as_deref(),
            Some("sales-dashboard-v2")
        );
        assert_eq!(make("2024-report").as_deref(), Some("report"));
        assert_eq!(make("api"), None);
        assert_eq!(make("___"), None);
    }

    #[test]
    fn an_entry_point_that_could_be_more_than_a_name_is_not_written() {
        let tree = Tree::default();
        let foreign = Foreign {
            entrypoint: Some("app; rm -rf".into()),
            python: Some("3.12".into()),
            ..Foreign::default()
        };
        let runtime = runtime_for("fastapi", &foreign, &tree);
        assert_eq!(runtime.get("entrypoint"), None);
        assert_eq!(runtime.get("python").map(String::as_str), Some("3.12"));
        let foreign = Foreign {
            entrypoint: Some("../../etc/passwd".into()),
            ..Foreign::default()
        };
        assert!(runtime_for("streamlit", &foreign, &tree).is_empty());
    }

    #[test]
    fn a_detect_request_stays_within_the_limits_of_the_api() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("openseat.toml"), "x").unwrap();
        fs::write(dir.path().join("app.py"), "print(1)").unwrap();
        fs::write(dir.path().join("big.py"), vec![b'a'; 2 * 1024 * 1024]).unwrap();
        fs::write(dir.path().join("binary.py"), [0xff, 0xfe, 0x00]).unwrap();
        fs::write(dir.path().join("data.csv"), "a,b").unwrap();
        let request = detect_request(&bundle::walk(dir.path()).unwrap());
        assert_eq!(request.files.len(), 5);
        // Only small text files a type may read are sent, never data.
        assert_eq!(
            request.contents.keys().collect::<Vec<_>>(),
            ["app.py", "openseat.toml"]
        );
        assert!(request.within_limits());
    }
}
