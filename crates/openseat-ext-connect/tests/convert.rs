//! The Connect converter against the bundles both clients recorded, and
//! against hostile manifests.
//!
//! The fixtures are the recorded sample bundles of the research (Q22),
//! unpacked, with each package's `description` cut down to the fields the
//! converter reads. `members.txt` lists the archive's members as the client
//! wrote them: R with `./` and directory members, Python without.
//! `expected-renv.lock` is what the research's converter wrote from the
//! same manifest; for `e19-plain` it is the lockfile of experiment E19.

use openseat_ext_connect::ConnectConverter;
use openseat_ext_connect::convert::{PLACEHOLDER_SPACE, codes};
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, Refusal};
use openseat_types::ports::FileEntry;
use openseat_types::project::ProjectFile;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn fixture_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// The archive's members of a recorded bundle, with their content.
fn fixture(name: &str) -> Vec<(String, Option<Vec<u8>>)> {
    let dir = fixture_dir(name);
    let members = std::fs::read_to_string(dir.join("members.txt")).unwrap();
    members
        .lines()
        .map(|member| {
            let content = if member.ends_with('/') {
                None
            } else {
                let path = member.trim_start_matches("./");
                Some(std::fs::read(dir.join("archive").join(path)).unwrap())
            };
            (member.to_owned(), content)
        })
        .collect()
}

fn run(
    converter: ConnectConverter,
    members: &[(String, Option<Vec<u8>>)],
) -> Result<Conversion, Refusal> {
    let files: Vec<FileEntry> = members
        .iter()
        .map(|(path, content)| FileEntry {
            path: path.clone(),
            size: content.as_ref().map_or(0, |c| c.len() as u64),
            mode: 0o644,
        })
        .collect();
    let read = |path: &str, max: u64| -> Option<Vec<u8>> {
        let (_, content) = members.iter().find(|(p, _)| p == path)?;
        let content = content.as_ref()?;
        (content.len() as u64 <= max).then(|| content.clone())
    };
    converter.describe(&files, &read)
}

fn convert(name: &str) -> Result<Conversion, Refusal> {
    run(ConnectConverter::new(), &fixture(name))
}

fn added<'a>(c: &'a Conversion, path: &str) -> Option<&'a [u8]> {
    c.add_files
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, b)| b.as_slice())
}

fn project(c: &Conversion) -> ProjectFile {
    let text = std::str::from_utf8(added(c, "openseat.toml").expect("a project file")).unwrap();
    ProjectFile::parse(text).expect("the generated project file parses")
}

struct Expect {
    fixture: &'static str,
    content_type: &'static str,
    settings: &'static [(&'static str, &'static str)],
    interpreter: Option<(&'static str, &'static str)>,
    lock: Lock,
    keep: &'static [&'static str],
}

/// The lock of a recorded Python bundle; `add` are the packages the Hub
/// adds because Connect supplies them.
fn python_lock(add: &[&str]) -> Lock {
    Lock::ReusePythonOrResolve {
        package_file: "requirements.txt".to_owned(),
        python: "3.13.18".to_owned(),
        add_requirements: add.iter().map(|a| (*a).to_owned()).collect(),
    }
}

#[test]
fn the_recorded_bundles_of_both_clients_convert() {
    let table = [
        Expect {
            fixture: "py-fastapi",
            content_type: "fastapi",
            settings: &[("entrypoint", "app:app")],
            interpreter: Some(("python", "3.13.18")),
            lock: python_lock(&["uvicorn"]),
            keep: &["app.py", "manifest.json", "requirements.txt"],
        },
        Expect {
            fixture: "py-shiny",
            content_type: "shiny-python",
            settings: &[("entrypoint", "app:app")],
            interpreter: Some(("python", "3.13.18")),
            lock: python_lock(&["uvicorn"]),
            keep: &["app.py", "manifest.json", "requirements.txt"],
        },
        Expect {
            fixture: "py-quarto",
            content_type: "quarto",
            settings: &[("input", "report.qmd")],
            interpreter: Some(("python", "3.13.18")),
            lock: python_lock(&[]),
            keep: &["manifest.json", "report.qmd", "requirements.txt"],
        },
        Expect {
            fixture: "r-shiny",
            content_type: "shiny-r",
            settings: &[("appdir", ".")],
            interpreter: Some(("r", "4.3.3")),
            lock: Lock::Generated,
            keep: &["app.R", "manifest.json"],
        },
        Expect {
            fixture: "r-shiny-renv",
            content_type: "shiny-r",
            settings: &[("appdir", ".")],
            interpreter: Some(("r", "4.3.3")),
            lock: Lock::InBundle("renv.lock".to_owned()),
            keep: &["app.R", "manifest.json", "renv.lock"],
        },
        Expect {
            fixture: "r-plumber",
            content_type: "plumber",
            settings: &[("entrypoint", "plumber.R")],
            interpreter: Some(("r", "4.3.3")),
            lock: Lock::Generated,
            keep: &["manifest.json", "plumber.R"],
        },
        Expect {
            fixture: "r-rmd",
            content_type: "rmarkdown",
            settings: &[("input", "report.Rmd")],
            interpreter: Some(("r", "4.3.3")),
            lock: Lock::Generated,
            keep: &["manifest.json", "report.Rmd"],
        },
        Expect {
            fixture: "r-quarto",
            content_type: "quarto",
            settings: &[("input", "report.qmd")],
            interpreter: Some(("r", "4.3.3")),
            lock: Lock::Generated,
            keep: &["manifest.json", "report.qmd"],
        },
    ];
    for e in table {
        let c = convert(e.fixture).unwrap_or_else(|r| panic!("{}: {r:?}", e.fixture));
        assert_eq!(c.content_type, e.content_type, "{}", e.fixture);
        let settings: BTreeMap<String, String> = e
            .settings
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        assert_eq!(c.type_settings, settings, "{}", e.fixture);
        assert_eq!(
            c.interpreter,
            e.interpreter.map(|(l, v)| (l.to_owned(), v.to_owned())),
            "{}",
            e.fixture
        );
        assert_eq!(c.lock, e.lock, "{}", e.fixture);
        assert_eq!(c.keep_files, e.keep, "{}", e.fixture);
        assert_eq!(
            added(&c, "renv.lock").is_some(),
            e.lock == Lock::Generated,
            "{}",
            e.fixture
        );

        // The project file reads with the Hub's own parser and says what
        // the conversion says.
        let p = project(&c);
        assert_eq!(p.space.name.as_str(), PLACEHOLDER_SPACE);
        assert_eq!(p.space.content_type, e.content_type, "{}", e.fixture);
        let mut runtime = settings.clone();
        if let Some((language, version)) = e.interpreter {
            runtime.insert(language.to_owned(), version.to_owned());
        }
        assert_eq!(p.runtime, runtime, "{}", e.fixture);
        assert_eq!(p.settings().compat.connect_identity, Some(true));
        assert_eq!(
            p.settings(),
            openseat_types::settings::SpaceSettings {
                compat: p.compat.clone(),
                ..Default::default()
            },
            "{}: no space setting but [compat]",
            e.fixture
        );
        assert!(c.notes[0].contains(e.content_type), "{}", e.fixture);
    }
}

#[test]
fn finished_html_is_refused_until_the_hub_has_the_static_type() {
    for name in ["py-static", "r-static"] {
        let r = convert(name).unwrap_err();
        assert_eq!(r.code, codes::MODE_UNSUPPORTED);
        assert!(r.message.contains("`static`"), "{}", r.message);
        assert!(!r.message.ends_with(", static"), "{}", r.message);
    }
    let with_static = ConnectConverter::new().with_static_type(true);
    let c = run(with_static, &fixture("py-static")).unwrap();
    assert_eq!(c.content_type, "static");
    assert_eq!(c.type_settings["directory"], ".");
    assert_eq!(c.type_settings["index"], "index.html");
    assert_eq!(c.lock, Lock::None);
    assert_eq!(c.interpreter, None);
    assert_eq!(
        c.keep_files,
        ["img/a.svg", "index.html", "manifest.json", "other.html"]
    );
    // R's deployDoc() sends the page and what it refers to, under `./`,
    // with a directory member.
    let c = run(with_static, &fixture("r-static")).unwrap();
    assert_eq!(c.keep_files, ["img/a.svg", "index.html", "manifest.json"]);
    assert_eq!(c.interpreter, None);
}

#[test]
fn a_generated_renv_lock_is_the_one_the_research_wrote() {
    for name in ["r-shiny", "r-plumber", "r-rmd", "r-quarto", "e19-plain"] {
        let c = convert(name).unwrap();
        let generated = std::str::from_utf8(added(&c, "renv.lock").unwrap()).unwrap();
        let golden = std::fs::read_to_string(fixture_dir(name).join("expected-renv.lock")).unwrap();
        assert_eq!(generated.trim_end(), golden.trim_end(), "{name}");
    }
    // E19: CRAN, a CRAN-like repository and GitHub.
    let c = convert("e19-plain").unwrap();
    let lock: serde_json::Value = serde_json::from_slice(added(&c, "renv.lock").unwrap()).unwrap();
    assert_eq!(lock["Packages"]["glue"]["Repository"], "CRAN");
    assert_eq!(lock["Packages"]["openseatdemo"]["Repository"], "openseat");
    assert_eq!(lock["Packages"]["praise"]["Source"], "GitHub");
    assert_eq!(lock["Packages"]["praise"]["RemoteUsername"], "rladies");
    assert!(lock["Packages"]["praise"].get("Hash").is_none());
    let repositories: Vec<&String> = c
        .notes
        .iter()
        .filter(|n| n.contains("looked for"))
        .collect();
    assert_eq!(repositories.len(), 2, "{:?}", c.notes);
    assert!(
        c.notes
            .iter()
            .any(|n| n.contains("`praise`") && n.contains("version control"))
    );
}

#[test]
fn a_named_space_is_written_into_the_project_file() {
    let members = fixture("py-fastapi");
    let files: Vec<FileEntry> = members
        .iter()
        .map(|(p, c)| FileEntry {
            path: p.clone(),
            size: c.as_ref().map_or(0, |c| c.len() as u64),
            mode: 0o644,
        })
        .collect();
    let read = |path: &str, _: u64| {
        members
            .iter()
            .find(|(p, _)| p == path)
            .and_then(|(_, c)| c.clone())
    };
    let c = ConnectConverter::new()
        .convert(&files, &read, &"sales-api".parse().unwrap())
        .unwrap();
    assert_eq!(project(&c).space.name.as_str(), "sales-api");
    assert_eq!(ConnectConverter::new().format(), "connect");
}

#[test]
fn the_conversion_is_a_function_of_its_input() {
    for name in ["py-fastapi", "r-shiny", "e19-plain"] {
        assert_eq!(convert(name), convert(name));
    }
}

// Hostile and unusual bundles, built in memory.

fn bundle(manifest: &serde_json::Value, others: &[(&str, &str)]) -> Vec<(String, Option<Vec<u8>>)> {
    let mut members = vec![(
        "manifest.json".to_owned(),
        Some(serde_json::to_vec(manifest).unwrap()),
    )];
    for (path, content) in others {
        members.push(((*path).to_owned(), Some(content.as_bytes().to_vec())));
    }
    members
}

fn files_of(others: &[(&str, &str)]) -> serde_json::Value {
    others
        .iter()
        .map(|(p, _)| ((*p).to_owned(), serde_json::json!({"checksum": "x"})))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn python_manifest(mode: &str, entrypoint: &str, others: &[(&str, &str)]) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "metadata": {"appmode": mode, "entrypoint": entrypoint},
        "python": {"version": "3.12.4",
                   "package_manager": {"name": "pip", "package_file": "requirements.txt"}},
        "files": files_of(others),
    })
}

fn python_app(entrypoint: &str, others: &[(&str, &str)]) -> Result<Conversion, Refusal> {
    run(
        ConnectConverter::new(),
        &bundle(
            &python_manifest("python-fastapi", entrypoint, others),
            others,
        ),
    )
}

fn package(
    source: Option<&str>,
    repository: Option<&str>,
    name: &str,
    version: &str,
) -> serde_json::Value {
    serde_json::json!({"Source": source, "Repository": repository,
                       "description": {"Package": name, "Version": version}})
}

fn r_app(packages: serde_json::Value) -> Result<Conversion, Refusal> {
    let others = [("app.R", "library(shiny)")];
    let manifest = serde_json::json!({
        "version": 1, "platform": "4.4.1",
        "metadata": {"appmode": "shiny", "primary_rmd": null},
        "packages": packages,
        "files": files_of(&others),
    });
    run(ConnectConverter::new(), &bundle(&manifest, &others))
}

fn refused(result: Result<Conversion, Refusal>, code: openseat_types::ErrorCode) -> Refusal {
    let r = result.expect_err("refused");
    assert_eq!(r.code, code, "{r:?}");
    r
}

const APP: (&str, &str) = ("app.py", "app = 1");
const REQUIREMENTS: (&str, &str) = ("requirements.txt", "fastapi\nuvicorn\n");

#[test]
fn python_entry_points() {
    let ok = |entrypoint: &str, others: &[(&str, &str)]| {
        python_app(entrypoint, others).unwrap().type_settings["entrypoint"].clone()
    };
    assert_eq!(ok("app", &[APP, REQUIREMENTS]), "app:app");
    assert_eq!(ok("app:api", &[APP, REQUIREMENTS]), "app:api");
    assert_eq!(
        ok("pkg.main:create", &[APP, REQUIREMENTS]),
        "pkg.main:create"
    );
    // A file name, as a publisher may write it (a departure, see the
    // crate's notes): the module of that file.
    assert_eq!(ok("app.py", &[APP, REQUIREMENTS]), "app:app");
    for bad in [
        "--help",
        "app:app:app",
        "app;rm -rf ~",
        "app:app\"\n[launch]\ncommand = [\"sh\"]",
        "app:{env}",
        "../app",
        "",
        "app:",
        ".app",
    ] {
        let r = refused(
            python_app(bad, &[APP, REQUIREMENTS]),
            codes::MANIFEST_INVALID,
        );
        assert_eq!(r.detail.as_deref(), Some("metadata.entrypoint"), "{bad:?}");
    }
    refused(
        python_app(&"a".repeat(5000), &[APP, REQUIREMENTS]),
        codes::MANIFEST_INVALID,
    );
}

#[test]
fn streamlit_runs_a_file() {
    let others = [("streamlit_app.py", "import streamlit"), REQUIREMENTS];
    let run_with = |entrypoint: &str| {
        run(
            ConnectConverter::new(),
            &bundle(
                &python_manifest("python-streamlit", entrypoint, &others),
                &others,
            ),
        )
    };
    let c = run_with("streamlit_app").unwrap();
    assert_eq!(c.content_type, "streamlit");
    assert_eq!(c.type_settings["entrypoint"], "streamlit_app.py");
    assert_eq!(
        run_with("./streamlit_app.py").unwrap().type_settings["entrypoint"],
        "streamlit_app.py"
    );
    refused(run_with("other"), codes::MANIFEST_INVALID);
    refused(run_with("--server.port=1"), codes::MANIFEST_INVALID);
}

#[test]
fn paths_in_the_manifest_are_checked() {
    let doc = |primary_rmd: &str, others: &[(&str, &str)]| {
        let manifest = serde_json::json!({
            "platform": "4.3.3",
            "metadata": {"appmode": "rmd-static", "primary_rmd": primary_rmd},
            "packages": {"rmarkdown": package(Some("CRAN"), Some("https://cran.example.com"), "rmarkdown", "2.29")},
            "files": files_of(others),
        });
        run(ConnectConverter::new(), &bundle(&manifest, others))
    };
    let report = [("report.Rmd", "# hi")];
    assert_eq!(
        doc("./report.Rmd", &report).unwrap().type_settings["input"],
        "report.Rmd"
    );
    for bad in [
        "../x.Rmd",
        "/etc/passwd",
        "-x.Rmd",
        "a/../report.Rmd",
        "missing.Rmd",
        "re port.Rmd",
    ] {
        let r = refused(doc(bad, &report), codes::MANIFEST_INVALID);
        assert_eq!(r.detail.as_deref(), Some("metadata.primary_rmd"), "{bad}");
    }
    // A document whose name cannot be a setting asks to be renamed.
    let spaced = [("my report.Rmd", "# hi")];
    let r = refused(doc("my report.Rmd", &spaced), codes::MANIFEST_INVALID);
    assert!(r.message.contains("rename"), "{}", r.message);

    // Keys of `files`.
    for (key, present) in [
        ("missing.R", false),
        ("/etc/passwd", false),
        ("../outside", false),
        ("a\\b.R", false),
    ] {
        let mut others = vec![("app.R", "1")];
        if present {
            others.push((key, "x"));
        }
        let mut manifest = serde_json::json!({
            "platform": "4.3.3", "metadata": {"appmode": "shiny"},
            "packages": {"shiny": package(Some("CRAN"), Some("https://cran.example.com"), "shiny", "1.9.1")},
            "files": files_of(&others),
        });
        manifest["files"][key] = serde_json::json!({});
        let r = refused(
            run(ConnectConverter::new(), &bundle(&manifest, &others)),
            codes::MANIFEST_INVALID,
        );
        assert_eq!(r.detail.as_deref(), Some("files"), "{key}");
    }
    // A name the Hub reserves is left out with a note; a leading `-` is
    // only a file name here.
    let others = [("app.R", "1"), (".openseat/state", "x"), ("-rf", "x")];
    let manifest = serde_json::json!({
        "platform": "4.3.3", "metadata": {"appmode": "shiny"},
        "packages": {"shiny": package(Some("CRAN"), Some("https://cran.example.com"), "shiny", "1.9.1")},
        "files": files_of(&others),
    });
    let c = run(ConnectConverter::new(), &bundle(&manifest, &others)).unwrap();
    assert!(c.keep_files.contains(&"-rf".to_owned()));
    assert!(!c.keep_files.iter().any(|f| f.starts_with(".openseat")));
    assert!(
        c.notes.iter().any(|n| n.contains("reserves")),
        "{:?}",
        c.notes
    );
}

#[test]
fn archive_members_are_normalised_and_checked() {
    let manifest = serde_json::json!({
        "platform": "4.3.3", "metadata": {"appmode": "api"},
        "packages": {"plumber": package(Some("CRAN"), Some("https://cran.example.com"), "plumber", "1.2.1")},
        "files": {"entrypoint.R": {}, "data/x.csv": {}},
    });
    let mut members = bundle(
        &manifest,
        &[
            ("./entrypoint.R", "pr()"),
            ("./data/x.csv", "1"),
            ("./notes.txt", "n"),
        ],
    );
    members[0].0 = "./manifest.json".to_owned();
    members.push(("./data/".to_owned(), None));
    members.push(("./".to_owned(), None));
    let c = run(ConnectConverter::new(), &members).unwrap();
    assert_eq!(c.type_settings["entrypoint"], "entrypoint.R");
    assert_eq!(
        c.keep_files,
        ["data/x.csv", "entrypoint.R", "manifest.json"]
    );
    assert!(
        c.notes
            .iter()
            .any(|n| n.contains("1 files of the archive are not listed"))
    );

    for bad in ["../evil", "/abs", "a//b"] {
        let mut m = members.clone();
        m.push((bad.to_owned(), Some(b"x".to_vec())));
        refused(run(ConnectConverter::new(), &m), codes::MANIFEST_INVALID);
    }
    let mut twice = members.clone();
    twice.push(("entrypoint.R".to_owned(), Some(b"x".to_vec())));
    refused(
        run(ConnectConverter::new(), &twice),
        codes::MANIFEST_INVALID,
    );
}

#[test]
fn the_manifest_itself_is_checked() {
    refused(
        run(
            ConnectConverter::new(),
            &[("app.R".to_owned(), Some(b"1".to_vec()))],
        ),
        codes::MANIFEST_INVALID,
    );
    let big = format!(
        r#"{{"metadata": {{"appmode": "shiny"}}, "files": {{}}, "pad": "{}"}}"#,
        "x".repeat(1024 * 1024)
    );
    let r = refused(
        run(
            ConnectConverter::new(),
            &[("manifest.json".to_owned(), Some(big.into_bytes()))],
        ),
        codes::MANIFEST_INVALID,
    );
    assert!(r.message.contains("1 MiB"), "{}", r.message);
    for text in [
        "not json",
        "[1]",
        r#"{"metadata": {"appmode": "shiny"}, "files": {"app.R": 1}, "version": "1.0"}"#,
    ] {
        refused(
            run(
                ConnectConverter::new(),
                &[("manifest.json".to_owned(), Some(text.as_bytes().to_vec()))],
            ),
            codes::MANIFEST_INVALID,
        );
    }
}

fn static_site(
    metadata: serde_json::Value,
    others: &[(&str, &str)],
) -> Result<Conversion, Refusal> {
    let manifest = serde_json::json!({
        "version": 1,
        "metadata": metadata,
        "files": files_of(others),
    });
    run(
        ConnectConverter::new().with_static_type(true),
        &bundle(&manifest, others),
    )
}

#[test]
fn finished_html_is_served_from_the_directory_of_its_page() {
    // The recorded bundles: the whole bundle is served, and the log says
    // that the manifest and the project file are served with it.
    for name in ["py-static", "r-static"] {
        let c = run(
            ConnectConverter::new().with_static_type(true),
            &fixture(name),
        )
        .unwrap();
        let p = project(&c);
        assert_eq!(p.space.content_type, "static", "{name}");
        assert_eq!(p.runtime["directory"], ".", "{name}");
        assert_eq!(p.runtime["index"], "index.html", "{name}");
        assert!(
            c.notes
                .iter()
                .any(|n| n.contains("manifest.json and the generated openseat.toml")),
            "{name}: {:?}",
            c.notes
        );
        assert!(c.add_files.iter().all(|(path, _)| path == "openseat.toml"));
    }
    // R's manifest carries the R version; finished pages do not use it.
    let c = run(
        ConnectConverter::new().with_static_type(true),
        &fixture("r-static"),
    )
    .unwrap();
    assert!(
        c.notes.iter().any(|n| n.contains("without an interpreter")),
        "{:?}",
        c.notes
    );

    // A page below the top: its directory is served, with the page as
    // the index; what lies outside it is kept and the log says it is not
    // served.
    let files = [
        ("site/report.html", "<p>r</p>"),
        ("site/img/a.svg", "<svg/>"),
        ("notes.txt", "n"),
    ];
    let c = static_site(
        serde_json::json!({"appmode": "static", "primary_html": "./site/report.html"}),
        &files,
    )
    .unwrap();
    assert_eq!(c.type_settings["directory"], "site");
    assert_eq!(c.type_settings["index"], "report.html");
    assert_eq!(
        c.keep_files,
        [
            "manifest.json",
            "notes.txt",
            "site/img/a.svg",
            "site/report.html"
        ]
    );
    assert!(
        c.notes
            .iter()
            .any(|n| n.contains("only the files below `site` are served; 1 listed files")),
        "{:?}",
        c.notes
    );
    assert!(!c.notes.iter().any(|n| n.contains("without an interpreter")));
    // Publisher names the page in `entrypoint` alone.
    let c = static_site(
        serde_json::json!({"appmode": "static", "entrypoint": "site/report.html"}),
        &files,
    )
    .unwrap();
    assert_eq!(c.type_settings["directory"], "site");
}

#[test]
fn the_page_of_finished_html_is_checked_as_every_path_of_a_manifest() {
    let files = [("index.html", ""), ("a b.html", ""), ("-x.html", "")];
    for (page, field) in [
        ("../index.html", "metadata.primary_html"),
        ("/etc/passwd", "metadata.primary_html"),
        ("site/../../index.html", "metadata.primary_html"),
        ("-x.html", "metadata.primary_html"),
        ("a b.html", "metadata.primary_html"),
        ("missing.html", "metadata.primary_html"),
        (".openseat/x.html", "metadata.primary_html"),
    ] {
        let r = refused(
            static_site(
                serde_json::json!({"appmode": "static", "primary_html": page}),
                &files,
            ),
            codes::MANIFEST_INVALID,
        );
        assert_eq!(r.detail.as_deref(), Some(field), "{page}");
    }
    // An entry point is checked the same way.
    let r = refused(
        static_site(
            serde_json::json!({"appmode": "static", "entrypoint": "../x.html"}),
            &files,
        ),
        codes::MANIFEST_INVALID,
    );
    assert_eq!(r.detail.as_deref(), Some("metadata.entrypoint"));
    // A manifest that names no page.
    let r = refused(
        static_site(serde_json::json!({"appmode": "static"}), &files),
        codes::MANIFEST_INVALID,
    );
    assert!(r.message.contains("names no page"), "{}", r.message);
}

#[test]
fn r_markdown_renders_the_document_the_manifest_names() {
    let renv = (
        "renv.lock",
        r#"{"R": {"Version": "4.3.3"}, "Packages": {}}"#,
    );
    let rmd = |metadata: serde_json::Value, others: &[(&str, &str)]| {
        let manifest = serde_json::json!({
            "version": 1, "platform": "4.3.3",
            "metadata": metadata,
            "files": files_of(others),
        });
        run(ConnectConverter::new(), &bundle(&manifest, others))
    };
    let files = [("a.Rmd", ""), ("b.Rmd", ""), renv];
    let c = rmd(
        serde_json::json!({"appmode": "rmd-static", "primary_rmd": "b.Rmd"}),
        &files,
    )
    .unwrap();
    assert_eq!(c.content_type, "rmarkdown");
    assert_eq!(c.type_settings["input"], "b.Rmd");
    assert_eq!(c.interpreter, Some(("r".to_owned(), "4.3.3".to_owned())));
    assert_eq!(c.lock, Lock::InBundle("renv.lock".to_owned()));
    // Without `primary_rmd`, the entry point.
    let c = rmd(
        serde_json::json!({"appmode": "rmd-static", "entrypoint": "a.Rmd"}),
        &files,
    )
    .unwrap();
    assert_eq!(c.type_settings["input"], "a.Rmd");
    // Parameters are not offered: the log says the defaults are used.
    let c = rmd(
        serde_json::json!({"appmode": "rmd-static", "primary_rmd": "a.Rmd", "has_parameters": true}),
        &files,
    )
    .unwrap();
    assert!(
        c.notes
            .iter()
            .any(|n| n.contains("keeps the declarations of the active version")),
        "{:?}",
        c.notes
    );
    // Neither: no document is named.
    let r = refused(
        rmd(serde_json::json!({"appmode": "rmd-static"}), &files),
        codes::MANIFEST_INVALID,
    );
    assert_eq!(r.detail.as_deref(), Some("metadata.primary_rmd"));
    // An R document without renv.lock and packages has nothing to restore.
    refused(
        rmd(
            serde_json::json!({"appmode": "rmd-static", "primary_rmd": "a.Rmd"}),
            &[("a.Rmd", "")],
        ),
        codes::LOCKFILE_MISSING,
    );
}

#[test]
fn unknown_modes_are_refused_with_the_modes_that_work() {
    for mode in [
        "python-dash",
        "jupyter-static",
        "shiny-rmd",
        "rmd-shiny",
        "quarto-shiny",
        "jupyter-voila",
        "tensorflow-saved-model",
        "mode\"\n[x]",
    ] {
        let manifest = serde_json::json!({"metadata": {"appmode": mode}, "files": {}});
        let r = refused(
            run(ConnectConverter::new(), &bundle(&manifest, &[])),
            codes::MODE_UNSUPPORTED,
        );
        assert!(r.message.contains("python-fastapi"), "{}", r.message);
        assert!(r.message.contains("rmd-static"), "{}", r.message);
        assert!(!r.message.contains('\n'), "{}", r.message);
        // The Hub's converter has the `static` type, and lists its mode.
        let r = refused(
            run(
                ConnectConverter::new().with_static_type(true),
                &bundle(&manifest, &[]),
            ),
            codes::MODE_UNSUPPORTED,
        );
        assert!(r.message.ends_with(", static"), "{}", r.message);
        assert!(r.message.contains("quarto-static"), "{}", r.message);
    }
}

#[test]
fn quarto_finds_its_document() {
    let quarto = |metadata: serde_json::Value, others: &[(&str, &str)]| {
        let manifest = serde_json::json!({
            "metadata": metadata,
            "quarto": {"version": "1.8.25", "engines": ["jupyter"]},
            "python": {"version": "3.13.18", "package_manager": {"name": "pip", "package_file": "requirements.txt"}},
            "files": files_of(others),
        });
        run(ConnectConverter::new(), &bundle(&manifest, others))
    };
    let req = ("requirements.txt", "jupyter\n");
    let mode = serde_json::json!({"appmode": "quarto-static"});
    // Publisher names the document in `entrypoint`.
    let c = quarto(
        serde_json::json!({"appmode": "quarto-static", "entrypoint": "b.qmd"}),
        &[("a.qmd", ""), ("b.qmd", ""), req],
    )
    .unwrap();
    assert_eq!(c.type_settings["input"], "b.qmd");
    let c = quarto(
        serde_json::json!({"appmode": "quarto-static", "entrypoint": "nb.ipynb"}),
        &[("nb.ipynb", "{}"), req],
    )
    .unwrap();
    assert_eq!(c.type_settings["input"], "nb.ipynb");
    // Two documents and no project: no document is named.
    let r = refused(
        quarto(mode.clone(), &[("a.qmd", ""), ("b.qmd", ""), req]),
        codes::MANIFEST_INVALID,
    );
    assert!(r.message.contains("names no document"), "{}", r.message);
    // A project renders without an input.
    let c = quarto(
        mode.clone(),
        &[
            ("a.qmd", ""),
            ("b.qmd", ""),
            ("_quarto.yml", "project:\n"),
            req,
        ],
    )
    .unwrap();
    assert_eq!(c.type_settings.get("input"), None);
    assert!(c.keep_files.contains(&"_quarto.yml".to_owned()));
    // A document without code and without packages needs no language.
    let manifest = serde_json::json!({"metadata": {"appmode": "quarto-static", "primary_rmd": "d.qmd"},
                                      "files": {"d.qmd": {}}});
    let c = run(
        ConnectConverter::new(),
        &bundle(&manifest, &[("d.qmd", "# hi")]),
    )
    .unwrap();
    assert_eq!((c.lock, c.interpreter), (Lock::None, None));
}

#[test]
fn r_package_sources() {
    let cran = |name: &str, version: &str| {
        package(
            Some("CRAN"),
            Some("https://cran.example.com"),
            name,
            version,
        )
    };
    // Bioconductor, a repository without an address, and no source at all
    // are refused, each named.
    let r = refused(
        r_app(serde_json::json!({
            "shiny": cran("shiny", "1.9.1"),
            "Biobase": package(Some("Bioconductor"), Some("https://bioconductor.org/packages/3.19/bioc"), "Biobase", "2.64.0"),
            "local": package(Some("internal"), None, "local", "0.1"),
            "mystery": package(None, None, "mystery", "1.0"),
        })),
        codes::PACKAGE_SOURCE_UNSUPPORTED,
    );
    for name in ["`Biobase`", "`local`", "`mystery`"] {
        assert!(r.message.contains(name), "{}", r.message);
    }
    assert!(!r.message.contains("`shiny`"), "{}", r.message);

    // GitHub is written as renv would, and left to the Hub's restore check.
    let mut github = package(Some("github"), None, "praise", "1.0.0");
    github["description"]["RemoteType"] = "github".into();
    github["description"]["RemoteUsername"] = "example".into();
    github["description"]["RemoteRepo"] = "praise".into();
    github["description"]["RemoteSha"] = "0123abcd".into();
    github["description"]["GithubRepo"] = "praise".into();
    let c = r_app(serde_json::json!({"shiny": cran("shiny", "1.9.1"), "praise": github})).unwrap();
    let lock: serde_json::Value = serde_json::from_slice(added(&c, "renv.lock").unwrap()).unwrap();
    assert_eq!(
        lock["Packages"]["praise"],
        serde_json::json!({"Package": "praise", "Version": "1.0.0", "Source": "GitHub",
                           "RemoteType": "github", "RemoteUsername": "example",
                           "RemoteRepo": "praise", "RemoteSha": "0123abcd"})
    );
    assert_eq!(lock["R"]["Version"], "4.4.1");

    // One repository name with two addresses.
    let r = refused(
        r_app(serde_json::json!({
            "shiny": cran("shiny", "1.9.1"),
            "glue": package(Some("CRAN"), Some("https://other.example.com"), "glue", "1.8.0"),
        })),
        codes::MANIFEST_INVALID,
    );
    assert!(r.message.contains("two addresses"), "{}", r.message);

    // No lockfile and no packages.
    let r = refused(r_app(serde_json::json!({})), codes::LOCKFILE_MISSING);
    assert!(r.message.contains("no renv.lock"), "{}", r.message);
    refused(r_app(serde_json::Value::Null), codes::LOCKFILE_MISSING);
}

#[test]
fn package_fields_cannot_break_the_lockfile() {
    let cran = |name: &str, version: &str| {
        package(
            Some("CRAN"),
            Some("https://cran.example.com"),
            name,
            version,
        )
    };
    for packages in [
        serde_json::json!({"shiny": cran("shiny", "1.0\"}, \"x\": {")}),
        serde_json::json!({"shi\"ny": cran("shi\"ny", "1.0")}),
        serde_json::json!({"shiny": cran("other", "1.0")}),
        serde_json::json!({"shiny": {"Source": "CRAN", "Repository": "https://cran.example.com",
                                     "description": {"Version": "1.0"}}}),
        serde_json::json!({"shiny": package(Some("CRAN"), Some("file:///srv/cran"), "shiny", "1.0")}),
        serde_json::json!({"shiny": package(Some("CRAN"), Some("https://a b"), "shiny", "1.0")}),
        serde_json::json!({"shiny": package(Some("CR\nAN"), Some("https://cran.example.com"), "shiny", "1.0")}),
        serde_json::json!({"shiny": {"Source": "github", "Repository": null,
                                     "description": {"Package": "shiny", "Version": "1.0", "RemoteRepo": "a\nb"}}}),
    ] {
        refused(r_app(packages), codes::MANIFEST_INVALID);
    }
    // Quotes in a repository name are only text in the JSON written.
    let c = r_app(serde_json::json!({
        "shiny": package(Some("my \"repo\""), Some("https://cran.example.com"), "shiny", "1.9.1"),
    }))
    .unwrap();
    let lock: serde_json::Value = serde_json::from_slice(added(&c, "renv.lock").unwrap()).unwrap();
    assert_eq!(lock["Packages"]["shiny"]["Repository"], "my \"repo\"");
    assert_eq!(lock["R"]["Repositories"][0]["Name"], "my \"repo\"");
}

#[test]
fn the_python_package_file_is_checked() {
    for line in [
        "-r other.txt",
        "--index-url https://example.org",
        "file:///etc/passwd",
        "git+https://example.org/repo.git",
        "pkg @ https://example.org/pkg.whl",
        "pkg==1 --hash=sha256:0123",
    ] {
        let text = format!("fastapi\n{line}\n");
        let r = refused(
            python_app("app", &[APP, ("requirements.txt", &text)]),
            codes::REQUIREMENTS_UNSUPPORTED,
        );
        assert!(r.message.contains("line 2"), "{}", r.message);
        assert!(
            r.message.contains(&line.escape_default().to_string()),
            "{}",
            r.message
        );
    }
    // No requirements.txt, pyproject.toml, a package manager of none.
    refused(python_app("app", &[APP]), codes::REQUIREMENTS_UNSUPPORTED);
    let others = [APP, ("pyproject.toml", "[project]\n")];
    let mut manifest = python_manifest("python-fastapi", "app", &others);
    manifest["python"]["package_manager"]["package_file"] = "pyproject.toml".into();
    let r = refused(
        run(ConnectConverter::new(), &bundle(&manifest, &others)),
        codes::REQUIREMENTS_UNSUPPORTED,
    );
    assert!(r.message.contains("requirements.txt"), "{}", r.message);
    let mut manifest = python_manifest("python-fastapi", "app", &[APP, REQUIREMENTS]);
    manifest["python"]["package_manager"]["name"] = "none".into();
    refused(
        run(
            ConnectConverter::new(),
            &bundle(&manifest, &[APP, REQUIREMENTS]),
        ),
        codes::REQUIREMENTS_UNSUPPORTED,
    );
    // A package file named elsewhere is used, and must be a safe path.
    let others = [APP, ("deps/prod.txt", "fastapi\n")];
    let mut manifest = python_manifest("python-fastapi", "app", &others);
    manifest["python"]["package_manager"]["package_file"] = "deps/prod.txt".into();
    let c = run(ConnectConverter::new(), &bundle(&manifest, &others)).unwrap();
    assert_eq!(
        c.lock,
        Lock::ReusePythonOrResolve {
            package_file: "deps/prod.txt".to_owned(),
            python: "3.12.4".to_owned(),
            add_requirements: vec!["uvicorn".to_owned()],
        }
    );
    assert!(
        c.notes.iter().any(|n| n.contains(
            "deps/prod.txt does not list uvicorn, which Connect supplies itself and the \
             content type `fastapi` needs"
        )),
        "{:?}",
        c.notes
    );
    // A package file that lists the server, in any spelling, gets nothing.
    let listed = [
        APP,
        ("requirements.txt", "fastapi\nUvicorn[standard]>=0.30\n"),
    ];
    let listing = python_manifest("python-fastapi", "app", &listed);
    let c = run(ConnectConverter::new(), &bundle(&listing, &listed)).unwrap();
    let Lock::ReusePythonOrResolve {
        add_requirements, ..
    } = &c.lock
    else {
        panic!("{:?}", c.lock);
    };
    assert!(add_requirements.is_empty());
    assert!(!c.notes.iter().any(|n| n.contains("Connect supplies")));
    // Streamlit needs no package of Connect's.
    let streamlit = [
        ("app.py", "import streamlit"),
        ("requirements.txt", "streamlit\n"),
    ];
    let of_streamlit = python_manifest("python-streamlit", "app.py", &streamlit);
    let c = run(ConnectConverter::new(), &bundle(&of_streamlit, &streamlit)).unwrap();
    assert!(
        matches!(&c.lock, Lock::ReusePythonOrResolve { add_requirements, .. } if add_requirements.is_empty()),
        "{:?}",
        c.lock
    );
    manifest["python"]["package_manager"]["package_file"] = "--output=/x".into();
    refused(
        run(ConnectConverter::new(), &bundle(&manifest, &others)),
        codes::MANIFEST_INVALID,
    );
    // The Python version must be one.
    let mut manifest = python_manifest("python-fastapi", "app", &[APP, REQUIREMENTS]);
    manifest["python"]["version"] = "3.12; rm".into();
    refused(
        run(
            ConnectConverter::new(),
            &bundle(&manifest, &[APP, REQUIREMENTS]),
        ),
        codes::MANIFEST_INVALID,
    );
}

#[test]
fn generated_files_win_and_python_lockfiles_are_dropped() {
    let others = [
        APP,
        REQUIREMENTS,
        ("uv.lock", "version = 1\n"),
        ("pylock.toml", "lock-version = \"1.0\"\n"),
        (
            "openseat.toml",
            "schema_version = 1\n[space]\nname = \"x\"\ntype = \"shiny-r\"\n",
        ),
    ];
    let c = python_app("app", &others).unwrap();
    assert_eq!(
        c.keep_files,
        ["app.py", "manifest.json", "requirements.txt"]
    );
    assert_eq!(project(&c).space.content_type, "fastapi");
    for name in ["uv.lock", "pylock.toml"] {
        assert!(
            c.notes.iter().any(|n| n.contains(name)),
            "{name}: {:?}",
            c.notes
        );
    }
    assert!(
        !c.notes.iter().any(|n| n.contains("not listed")),
        "{:?}",
        c.notes
    );
}

#[test]
fn shiny_and_plumber_need_their_files() {
    let shiny = |others: &[(&str, &str)]| {
        let manifest = serde_json::json!({"platform": "4.3.3", "metadata": {"appmode": "shiny"},
            "packages": {"shiny": package(Some("CRAN"), Some("https://cran.example.com"), "shiny", "1.9.1")},
            "files": files_of(others)});
        run(ConnectConverter::new(), &bundle(&manifest, others))
    };
    assert!(shiny(&[("ui.R", ""), ("server.R", "")]).is_ok());
    refused(shiny(&[("ui.R", "")]), codes::MANIFEST_INVALID);
    refused(shiny(&[("sub/app.R", "")]), codes::MANIFEST_INVALID);
    let manifest = serde_json::json!({"platform": "4.3.3", "metadata": {"appmode": "api"},
        "packages": {"plumber": package(Some("CRAN"), Some("https://cran.example.com"), "plumber", "1.2.1")},
        "files": {"api.R": {}}});
    refused(
        run(
            ConnectConverter::new(),
            &bundle(&manifest, &[("api.R", "")]),
        ),
        codes::MANIFEST_INVALID,
    );
}

#[test]
fn what_the_manifest_asks_and_the_hub_does_not_do_is_noted() {
    let mut manifest = python_manifest("python-fastapi", "app", &[APP, REQUIREMENTS]);
    manifest["environment"] = serde_json::json!({"image": "ghcr.io/example/image:1",
                                                  "python": {"requires": ">=3.11"}});
    manifest["metadata"]["content_category"] = "api".into();
    let c = run(
        ConnectConverter::new(),
        &bundle(&manifest, &[APP, REQUIREMENTS]),
    )
    .unwrap();
    assert!(
        c.notes.iter().any(|n| n.contains("execution image")),
        "{:?}",
        c.notes
    );
    assert!(
        c.notes.iter().any(|n| n.contains("environment.python")),
        "{:?}",
        c.notes
    );
    assert!(
        c.notes.iter().any(|n| n.contains("content category")),
        "{:?}",
        c.notes
    );
}
