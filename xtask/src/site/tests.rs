use super::links::PageMap;
use super::markdown::*;
use super::nav::{check_placement, read_nav};
use super::{Options, gather, list_docs};
use super::{contrast, pages};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/site");

fn paths(list: &[&str]) -> Vec<PathBuf> {
    list.iter().map(PathBuf::from).collect()
}

/// A copy of the fixture repository in a directory of its own.
fn copy_fixture(name: &str) -> PathBuf {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let (f, t) = (e.path(), to.join(e.file_name()));
            if f.is_dir() {
                copy(&f, &t);
            } else {
                std::fs::copy(&f, &t).unwrap();
            }
        }
    }
    let dir = std::env::temp_dir().join(format!("xtask-site-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy(Path::new(FIXTURE), &dir);
    dir
}

fn options(repo: &Path, version: &str) -> Options {
    Options {
        repo: repo.to_path_buf(),
        version: version.to_owned(),
        commit: "abc123".to_owned(),
        date: "2026-12-21".to_owned(),
        site_root: None,
        changelog_budget: 1 << 20,
        rust_dir: None,
        api_in: None,
    }
}

fn fixture_nav() -> String {
    std::fs::read_to_string(Path::new(FIXTURE).join("site/nav.toml")).unwrap()
}

const FIXTURE_DOCS: &[&str] = &[
    "docs/a.md",
    "docs/b.md",
    "docs/old-a.md",
    "docs/reference/gen.md",
];

#[test]
fn heading_ids_are_githubs() {
    for (text, id) in [
        (
            "`safeguards.backend_unprotected`",
            "safeguardsbackend_unprotected",
        ),
        (
            "Publishing with Connect's clients",
            "publishing-with-connects-clients",
        ),
        (
            "A rolling upgrade across one release (stage 5, piece 5.2e2)",
            "a-rolling-upgrade-across-one-release-stage-5-piece-52e2",
        ),
        (
            "`openseat-hub backend sweep <NAME> --list|--stop-unknown|--leave-unknown`",
            "openseat-hub-backend-sweep-name---list--stop-unknown--leave-unknown",
        ),
        (
            "What a cluster run of several Hubs outside showed (piece 6.4-J)",
            "what-a-cluster-run-of-several-hubs-outside-showed-piece-64-j",
        ),
        (
            "The *process* backend and [Podman](./podman.md)",
            "the-process-backend-and-podman",
        ),
        ("1. Build", "1-build"),
        ("snake_case and _em_", "snake_case-and-em"),
        ("Über <b>bold</b>", "über-bold"),
    ] {
        assert_eq!(github_id(text), id, "{text}");
    }
    let ids: Vec<_> = headings("## Status\n\n## Status\n\n## Status\n")
        .into_iter()
        .map(|h| h.id)
        .collect();
    assert_eq!(ids, ["status", "status-1", "status-2"]);
}

#[test]
fn a_hash_line_in_a_fenced_block_is_not_a_heading() {
    let md = "## A\n\n```bash\n# not a heading\n```\n\n*   item\n\n    ```yaml\n    # nor this\n    ```\n\n~~~\n# nor this\n~~~\n## B\n";
    assert_eq!(
        headings(md)
            .iter()
            .map(|h| h.text.as_str())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
    // A shorter run does not close a longer fence; another character does not either.
    let md = "````\n```\n# inside\n~~~~\n````\n# out\n";
    assert_eq!(headings(md).len(), 1);
}

#[test]
fn an_unplaced_document_fails_with_its_path() {
    let nav = read_nav(&fixture_nav().replace("  { doc = \"docs/b.md\" },\n", "")).unwrap();
    let err = check_placement(&nav, &paths(FIXTURE_DOCS)).unwrap_err();
    assert_eq!(err, ["docs/b.md is not placed in site/nav.toml"]);
    // A generated page that is neither placed nor held fails the same way.
    let nav =
        read_nav(&fixture_nav().replace("  { doc = \"docs/reference/gen.md\" },\n", "")).unwrap();
    let err = check_placement(&nav, &paths(FIXTURE_DOCS)).unwrap_err();
    assert_eq!(
        err,
        ["docs/reference/gen.md is not placed in site/nav.toml"]
    );
    // Held counts as placed.
    let held = fixture_nav().replace("  { doc = \"docs/reference/gen.md\" },\n", "")
        + "\n[[held]]\ndoc = \"docs/reference/gen.md\"\nuntil = \"later\"\n";
    check_placement(&read_nav(&held).unwrap(), &paths(FIXTURE_DOCS)).unwrap();
}

#[test]
fn a_placed_file_that_does_not_exist_fails_with_its_path() {
    let text = fixture_nav().replace("docs/b.md", "docs/c.md");
    let err = check_placement(&read_nav(&text).unwrap(), &paths(FIXTURE_DOCS)).unwrap_err();
    assert!(err.contains(&"docs/c.md is placed in site/nav.toml and does not exist".to_owned()));
    assert!(err.contains(&"docs/b.md is not placed in site/nav.toml".to_owned()));
    let twice = fixture_nav().replace("docs/b.md", "docs/a.md");
    let err = check_placement(&read_nav(&twice).unwrap(), &paths(FIXTURE_DOCS)).unwrap_err();
    assert!(err.contains(&"docs/a.md is placed twice in site/nav.toml".to_owned()));
}

#[test]
fn the_nav_is_read_in_full_and_a_bad_one_names_its_problem() {
    let nav = read_nav(&fixture_nav()).unwrap();
    assert_eq!(nav.sections.len(), 3);
    assert_eq!(nav.sections[0].pages.len(), 3);
    let err =
        read_nav("[[section]]\nid = \"x\"\ntitle = \"X\"\npages = [{ special = \"nope\" }]\n")
            .unwrap_err();
    assert!(
        err[0].contains("`special = \"nope\"` is not known"),
        "{err:?}"
    );
    assert!(read_nav("[[section]\n").is_err());
}

fn map_with(root: &Path) -> PageMap {
    let mut map = PageMap::new(root);
    let ids = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<_>>();
    map.insert(Path::new("docs/a.md"), "start/a.md", ids(&["local"]));
    map.insert(
        Path::new("docs/b.md"),
        "start/b.md",
        ids(&["first", "second"]),
    );
    map
}

fn outside(file: &Path, frag: Option<&str>, image: bool) -> String {
    let kind = if image { "RAW" } else { "OUT" };
    format!(
        "{kind}/{}{}",
        file.display(),
        frag.map(|f| format!("#{f}")).unwrap_or_default()
    )
}

#[test]
fn links_become_zola_links_and_a_broken_one_fails() {
    let root = Path::new(FIXTURE);
    let map = map_with(root);
    let md = "[x](./b.md#second) [y](#local) [z](../packaging/README.md#top) [h](https://example.test/a.md) [m](mailto:a@example.test)\n\
              `[c](./nope.md)` and [k](b.md)\n\n```\n[f](./nope.md)\n```\n";
    let got = map.rewrite(md, Path::new("docs/a.md"), &outside).unwrap();
    assert_eq!(
        got,
        "[x](@/start/b.md#second) [y](#local) [z](OUT/packaging/README.md#top) [h](https://example.test/a.md) [m](mailto:a@example.test)\n\
         `[c](./nope.md)` and [k](@/start/b.md)\n\n```\n[f](./nope.md)\n```\n"
    );
    let err = map
        .rewrite("[w](./b.md#nope)\n", Path::new("docs/a.md"), &outside)
        .unwrap_err();
    assert_eq!(
        err,
        [
            "docs/a.md:1: the link ./b.md#nope names the heading nope of docs/b.md, which does not exist"
        ]
    );
    let err = map
        .rewrite(
            "[w](./gone.md) [v](#absent)\n",
            Path::new("docs/a.md"),
            &outside,
        )
        .unwrap_err();
    assert_eq!(err.len(), 2);
    assert!(err[0].contains("names the file docs/gone.md, which does not exist"));
    assert!(err[1].contains("names the heading absent of docs/a.md"));
}

#[test]
fn a_readme_anchor_that_is_not_a_gathered_section_goes_outside() {
    let root = Path::new(FIXTURE);
    let mut map = map_with(root);
    map.insert(
        Path::new("README.md"),
        "start/limits.md",
        ["known-limitations".to_owned()].into(),
    );
    let got = map
        .rewrite(
            "[a](../README.md#known-limitations) [b](../README.md#status)\n",
            Path::new("docs/a.md"),
            &outside,
        )
        .unwrap();
    assert_eq!(
        got,
        "[a](@/start/limits.md#known-limitations) [b](OUT/README.md#status)\n"
    );
}

#[test]
fn an_alert_becomes_a_callout() {
    assert_eq!(
        alerts_to_callouts("> [!WARNING]\n> Be careful.\n> Twice.\n\nAfter.\n"),
        "{% callout(kind=\"warning\") %}\nBe careful.\nTwice.\n{% end %}\n\nAfter.\n"
    );
    assert_eq!(
        alerts_to_callouts("> [!IMPORTANT]\n> Read.\n"),
        "{% callout(kind=\"note\", title=\"Important\") %}\nRead.\n{% end %}\n"
    );
    assert!(alerts_to_callouts("> [!CAUTION]\n> x\n").contains("kind=\"danger\""));
    assert!(alerts_to_callouts("> [!TIP]\n> x\n").contains("kind=\"tip\""));
    // In a fenced block, and as an ordinary quote, nothing changes.
    let keep = "```\n> [!NOTE]\n> x\n```\n\n> quote\n";
    assert_eq!(alerts_to_callouts(keep), keep);
}

#[test]
fn a_shortcode_call_in_a_document_is_escaped() {
    let esc = |s: &str| escape_shortcodes(s).unwrap();
    assert_eq!(
        esc("```yaml\nrun: {{ foo() }} ${{ x.y }}\n```\n"),
        "```yaml\nrun: {{/* foo() */}} ${{ x.y }}\n```\n"
    );
    // A block shortcode: its end is escaped with it.
    assert_eq!(
        esc("{% bar(a=1) %}\ntext\n{% end %}\n"),
        "{%/* bar(a=1) */%}\ntext\n{%/* end */%}\n"
    );
    // The gatherer's own name is escaped too: a document cannot run it.
    assert_eq!(
        esc("{% callout(kind=\"note\") %}\nx\n{% end %}"),
        "{%/* callout(kind=\"note\") */%}\nx\n{%/* end */%}"
    );
    // What Zola does not read as a shortcode stays as it is.
    for same in [
        "{{ hashFiles('x') }}",
        "${{ matrix.os }}",
        "{{ a == b }}",
        "{{ f(x == 1) }}",
        "a { b } {c}",
        "{% if x %}",
    ] {
        assert_eq!(esc(same), same);
    }
    assert_eq!(esc("{{ empty() }}"), "{{/* empty() */}}");
}

#[test]
fn a_block_shortcode_without_its_end_or_an_end_alone_is_a_problem_with_its_line() {
    let err = escape_shortcodes("text\n\n{% end %}\n").unwrap_err();
    assert_eq!(err, ["3: a `{% end %}` closes no shortcode"]);
    let err = escape_shortcodes("a\n{% x(k=1) %}\nb\n").unwrap_err();
    assert_eq!(
        err,
        ["2: a block shortcode is opened and never closed with `{% end %}`"]
    );
}

#[test]
fn heading_ids_follow_githubs_edge_cases() {
    for (text, id) in [
        ("A &amp; B", "a--b"),
        ("Caf&eacute; &#233;", "café-é"),
        ("The [x][ref] and [y][]", "the-x-and-y"),
        ("Logo ![alt text](a.png) here", "logo--here"),
        (
            "See <https://example.test/a> now",
            "see-httpsexampletesta-now",
        ),
        ("snake__case and \\_x", "snake__case-and-_x"),
        ("_em_ and __strong__ and _open", "em-and-strong-and-_open"),
        ("e\u{301}cole", "e\u{301}cole"),
    ] {
        assert_eq!(github_id(text), id, "{text}");
    }
}

#[test]
fn a_heading_in_a_quote_or_a_list_item_has_no_id() {
    // Documented: only headings that start their line are read.
    assert!(headings("> ## quoted\n\n- ## item\n").is_empty());
}

#[test]
fn reference_definitions_images_and_spans_over_line_ends_are_handled() {
    let map = map_with(Path::new(FIXTURE));
    let md = "[r]: ./b.md#second \"title\"\n[bad]: ./b.md#nope\n\n![pic](../packaging/README.md) and [t](../packaging/README.md)\n\nA span `over\n[x](./nope.md)\nlines` then [y](./b.md).\n";
    let err = map
        .rewrite(md, Path::new("docs/a.md"), &outside)
        .unwrap_err();
    assert_eq!(
        err,
        [
            "docs/a.md:2: the link ./b.md#nope names the heading nope of docs/b.md, which does not exist"
        ]
    );
    let ok = md.replace("[bad]: ./b.md#nope\n", "");
    let got = map.rewrite(&ok, Path::new("docs/a.md"), &outside).unwrap();
    assert_eq!(
        got,
        "[r]: @/start/b.md#second \"title\"\n\n![pic](RAW/packaging/README.md) and [t](OUT/packaging/README.md)\n\nA span `over\n[x](./nope.md)\nlines` then [y](@/start/b.md).\n"
    );
}

#[test]
fn a_link_that_climbs_above_the_root_is_a_problem_with_its_line() {
    let map = map_with(Path::new(FIXTURE));
    let err = map
        .rewrite(
            "a\n\n[x](../../outside.md)\n",
            Path::new("docs/a.md"),
            &outside,
        )
        .unwrap_err();
    assert_eq!(
        err,
        ["docs/a.md:3: the link ../../outside.md climbs above the repository's root"]
    );
}

#[test]
fn the_fixture_gathers_into_pages_with_front_matter() {
    let repo = copy_fixture("gather");
    gather(&options(&repo, "dev")).unwrap();
    let read = |p: &str| std::fs::read_to_string(repo.join("site/content").join(p)).unwrap();

    let index = read("start/_index.md");
    assert!(index.contains("title = \"Start here\""), "{index}");
    assert!(index.contains("weight = 10"));
    assert!(index.contains("sort_by = \"weight\""));
    assert!(index.contains("insert_anchor_links = \"right\""));
    assert!(index.contains("nav_title = \"Start here\""));
    assert!(read("reference/_index.md").contains("weight = 20"));

    let a = read("start/a.md");
    assert!(
        a.starts_with("+++\ntitle = \"A doc\"\nweight = 10\n"),
        "{a}"
    );
    assert!(a.contains("aliases = [\"start/old-a/\"]"));
    assert!(a.contains("source = \"docs/a.md\""));
    assert!(a.contains("source_url = \"https://example.test/acme/product/blob/abc123/docs/a.md\""));
    assert!(a.contains("edit_url = \"https://example.test/acme/product/edit/main/docs/a.md\""));
    assert!(a.contains("nav_title = \"The doc\""));
    assert!(!a.contains("generated"));
    assert!(!a.contains("\n# A doc"), "the first heading is the title");
    assert!(a.contains("## Local {#local}"));
    assert!(a.contains("# a comment, not a heading\n"));
    assert!(!a.contains("# a comment, not a heading {#"));
    assert!(a.contains("[the second part](@/start/b.md#second)"));
    assert!(a.contains("edit_url"));
    assert!(a.contains("[here](#local)"));
    assert!(a.contains("(https://example.test/acme/product/blob/abc123/packaging/README.md)"));
    assert!(a.contains("[still works](@/start/a.md)"));
    assert!(a.contains("`[code](./nope.md)`"));
    assert!(a.contains("{% callout(kind=\"note\") %}\nA note.\n{% end %}"));
    assert!(a.contains("`{{/* foo() */}}`"));

    let b = read("start/b.md");
    assert!(b.contains("weight = 20"));
    assert!(b.contains("[generated page](@/reference/gen.md)"));

    let generated_page = read("reference/gen.md");
    assert!(generated_page.contains("generated = \"This page is generated from the code."));
    assert!(!generated_page.contains("edit_url"));
    assert!(!generated_page.contains("aliases"));

    let build = std::fs::read_to_string(repo.join("site/data/build.toml")).unwrap();
    assert_eq!(
        build,
        "version = \"dev\"\ncommit = \"abc123\"\ndate = \"2026-12-21\"\n"
    );

    // A release has no edit link; and a second gathering clears the first.
    std::fs::write(repo.join("site/content/stale.md"), "x").unwrap();
    gather(&options(&repo, "0.1")).unwrap();
    assert!(!repo.join("site/content/stale.md").exists());
    assert!(!read("start/a.md").contains("edit_url"));
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn every_problem_is_reported_and_nothing_is_written() {
    let repo = copy_fixture("problems");
    std::fs::write(
        repo.join("docs/a.md"),
        "# A\n\n[x](./b.md#nope) [y](./gone.md)\n",
    )
    .unwrap();
    std::fs::write(repo.join("docs/b.md"), "# B\n\n[z](#missing)\n").unwrap();
    let err = gather(&options(&repo, "dev")).unwrap_err();
    // The README's link to the changed a.md is the fourth.
    assert_eq!(err.len(), 4, "{err:?}");
    assert!(
        err.iter().all(|p| p.starts_with("docs/a.md:3:")
            || p.starts_with("docs/b.md:3:")
            || p.starts_with("README.md:3:")),
        "{err:?}"
    );
    assert!(!repo.join("site/content").exists());
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn a_placement_problem_does_not_hide_the_others() {
    let repo = copy_fixture("both");
    std::fs::write(repo.join("docs/extra.md"), "# Extra\n").unwrap();
    std::fs::write(repo.join("docs/b.md"), "# B\n\n[z](#missing)\n").unwrap();
    let err = gather(&options(&repo, "dev")).unwrap_err();
    assert_eq!(err.len(), 3, "{err:?}");
    assert!(err.contains(&"docs/extra.md is not placed in site/nav.toml".to_owned()));
    assert!(err.iter().any(|p| p.starts_with("docs/b.md:3:")));
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn the_fixture_has_its_readme_changelog_security_and_hub_toml_pages() {
    let repo = copy_fixture("specials");
    let mut o = options(&repo, "dev");
    o.site_root = Some("https://docs.example.test/".to_owned());
    gather(&o).unwrap();
    let read = |p: &str| std::fs::read_to_string(repo.join("site/content").join(p)).unwrap();

    // The landing page: the lead, the Status section, the newest entries.
    let home = read("_index.md");
    assert!(home.contains("title = \"Product\""), "{home}");
    assert!(home.contains("sort_by = \"weight\""));
    assert!(home.contains(
        "newest = [{ title = \"One\", path = \"@/project/changelog/unreleased.md#one\" }, { title = \"Two\", path = \"@/project/changelog/unreleased.md#two\" }]"
    ), "{home}");
    assert!(home.contains("A product, which is the lead. It has [a doc](@/start/a.md#local)."));
    assert!(home.contains("## Status {#status}"));
    // A README anchor goes to the page that holds it; a link to the title
    // of a page goes to the page.
    assert!(
        home.contains("[limits](@/start/known-limitations.md)"),
        "{home}"
    );
    assert!(home.contains("[the security page](@/project/security.md)"));
    assert!(!home.contains("Known limitations\n"));

    // A README section is a page; its sub-headings move up one level.
    let known = read("start/known-limitations.md");
    assert!(
        known.starts_with("+++\ntitle = \"Known limitations\"\nweight = 30\n"),
        "{known}"
    );
    assert!(known.contains("nav_title = \"Limits\""));
    assert!(known.contains("source = \"README.md\""));
    assert!(known.contains("edit_url = \"https://example.test/acme/product/edit/main/README.md\""));
    assert!(known.contains("[status](@/_index.md#status)"), "{known}");
    assert!(known.contains("[the README](@/_index.md)"));
    assert!(known.contains("\n## Details {#details}\n"), "{known}");
    assert!(known.contains("[the changelog](@/project/changelog/unreleased.md#one)"));
    assert!(known.contains("# not a heading\n"));
    assert!(!known.contains("not a heading {#"));

    // The changelog: a section, a page for each version, no edit link.
    let section = read("project/changelog/_index.md");
    assert!(section.contains("title = \"Changelog\""));
    assert!(section.contains("Versions follow semantic versioning."));
    let page = read("project/changelog/unreleased.md");
    assert!(page.contains("title = \"Unreleased\""), "{page}");
    assert!(page.contains("generated = \"This page is made from CHANGELOG.md"));
    assert!(!page.contains("edit_url"));
    assert!(page.contains("## One {#one}"));
    assert!(page.contains("[the README](@/_index.md#status)"));
    assert!(read("project/changelog/0-1-0.md").contains("## Older {#older}"));

    // Security and the example configuration.
    let security = read("project/security.md");
    assert!(security.contains("title = \"Security\""));
    assert!(security.contains("source = \"SECURITY.md\""));
    assert!(security.contains("edit_url"));
    let hub = read("reference/hub-toml.md");
    assert!(hub.contains("title = \"hub.toml by table\""));
    assert!(
        hub.contains("generated = \"This page is made from crates/openseat-types/hub.example.toml")
    );
    assert!(!hub.contains("edit_url"));
    assert!(hub.contains("## `[server]` {#server}\n\n```toml\n[server]\nhub_host = "));
    assert!(hub.contains("## `[database]` {#database}"));

    let build = std::fs::read_to_string(repo.join("site/data/build.toml")).unwrap();
    assert!(
        build.ends_with("site_root = \"https://docs.example.test/\"\n"),
        "{build}"
    );
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn a_readme_section_that_is_not_there_is_a_problem() {
    let repo = copy_fixture("noreadme");
    std::fs::write(
        repo.join("README.md"),
        "# Product\n\nLead.\n\n## Status\n\nx\n",
    )
    .unwrap();
    let err = gather(&options(&repo, "dev")).unwrap_err();
    assert!(
        err.contains(&"site/nav.toml: README.md has no section `## Known limitations`".to_owned()),
        "{err:?}"
    );
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn a_problem_in_a_readme_section_names_the_line_of_the_readme() {
    let repo = copy_fixture("readmeline");
    let readme = std::fs::read_to_string(repo.join("README.md"))
        .unwrap()
        .replace("- A limit,", "- A limit, see [it](./docs/gone.md),");
    std::fs::write(repo.join("README.md"), &readme).unwrap();
    let line = readme.lines().position(|l| l.contains("gone.md")).unwrap() + 1;
    let err = gather(&options(&repo, "dev")).unwrap_err();
    assert_eq!(
        err,
        [format!(
            "README.md:{line}: the link ./docs/gone.md names the file docs/gone.md, which does not exist"
        )]
    );
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn the_readme_is_split_by_its_sections() {
    let text = std::fs::read_to_string(Path::new(FIXTURE).join("README.md")).unwrap();
    let r = pages::readme(&text);
    assert_eq!(
        r.lead,
        "A product, which is the lead. It has [a doc](./docs/a.md#local)."
    );
    let names: Vec<&str> = r.sections.iter().map(|(h, _)| h.as_str()).collect();
    assert_eq!(names, ["Status", "Known limitations"]);
    assert!(r.sections[0].1.starts_with("Early."));
    // A `## ` line in a fenced block does not start a section.
    let fenced = pages::readme("# T\n\nLead.\n\n## A\n\n```\n## not\n```\n\n## B\n\nb\n");
    assert_eq!(fenced.sections.len(), 2);
    assert!(fenced.sections[0].1.contains("## not"));
    // The line of a section's text, counted from 0.
    let p = pages::sections(&text);
    assert_eq!(
        text.lines().nth(p[1].line).unwrap(),
        "Not much works yet. Back to the [status](#status), or to [the README](./README.md)."
    );
}

#[test]
fn the_changelog_has_one_page_per_version_and_its_newest_entries() {
    let md = "# Changelog\n\n## Unreleased\n\nIntro.\n\n### B\n\n- x\n\n### C\n\n- y\n\n## 0.1.0\n\n### A\n";
    let pages = pages::changelog(md);
    let slugs: Vec<&str> = pages.iter().map(|p| p.slug.as_str()).collect();
    assert_eq!(slugs, ["unreleased", "0-1-0"]);
    assert_eq!(pages[1].version, "0.1.0");
    assert!(pages[0].body.starts_with("Intro."));
    assert_eq!(
        pages::newest(md, 2),
        [
            ("B".to_owned(), "b".to_owned()),
            ("C".to_owned(), "c".to_owned())
        ]
    );
    assert_eq!(pages::newest(md, 1).len(), 1);
    assert_eq!(pages::newest(md, 9).len(), 2, "only the first section");
}

#[test]
fn the_example_configuration_is_split_by_table() {
    let example = "[server]\na = 1\n#   [database]\n#   kind = \"postgres\"\n[[auth.providers]]\n# [[auth.providers]]\n# [\"<a name>\"]. A page\n# [integrations] does not count here.\n";
    let md = pages::hub_toml(example);
    let headings: Vec<&str> = md.lines().filter(|l| l.starts_with("## ")).collect();
    assert_eq!(
        headings,
        [
            "## `[server]`",
            "## `[database]`",
            "## `[[auth.providers]]`"
        ]
    );
    // A repeated table joins its first section; prose with a bracket does not start one.
    assert!(md.contains(
        "```toml\n[[auth.providers]]\n\n# [[auth.providers]]\n# [\"<a name>\"]. A page\n# [integrations] does not count here.\n```"
    ), "{md}");
    assert!(md.contains("```toml\n[server]\na = 1\n```"));
    assert!(md.contains("```toml\n#   [database]\n#   kind = \"postgres\"\n```"));
}

const THEME_TOKENS: &str = include_str!("../../fixtures/site/tokens.css");

#[test]
fn a_weak_accent_is_refused() {
    let t = contrast::tokens(THEME_TOKENS).unwrap();
    let hex = |s: &str| contrast::hex(s).unwrap();
    let err = contrast::check_accent(&t, hex("#6fbf9f"), hex("#5fd0a5")).unwrap_err();
    assert!(
        err.iter()
            .any(|p| p.starts_with("accent_light #6fbf9f on bg #fbfaf7 is 2.09:1")),
        "{err:?}"
    );
    assert!(err.iter().all(|p| p.contains("accent_light")), "{err:?}");
    // The theme's own accents pass, and so do their ratios.
    contrast::check_accent(&t, hex("#0b6e4f"), hex("#5fd0a5")).unwrap();
    // A dark accent that is too dark, and a text on it that is too weak.
    let err = contrast::check_accent(&t, hex("#0b6e4f"), hex("#2a6b52")).unwrap_err();
    assert!(err.iter().any(|p| p.starts_with("accent_dark")), "{err:?}");
    assert!(err.iter().any(|p| p.starts_with("on-accent")), "{err:?}");
}

#[test]
fn the_ratio_is_wcags() {
    assert!((contrast::ratio([0, 0, 0], [255, 255, 255]) - 21.0).abs() < 1e-9);
    assert!((contrast::ratio([255, 255, 255], [255, 255, 255]) - 1.0).abs() < 1e-9);
    let t = contrast::tokens(THEME_TOKENS).unwrap();
    // The lowest pair the plan names: the accent on the surface, light.
    let r = contrast::ratio(t.light["accent"], t.light["surface"]);
    assert!((r - 6.0).abs() < 1.0, "{r}");
    assert_eq!(contrast::hex("#0B6E4F"), Some([11, 110, 79]));
    assert_eq!(contrast::hex("0b6e4f"), None);
    assert_eq!(contrast::hex("#0b6e4"), None);
}

#[test]
fn the_accent_is_checked_and_written_when_it_is_set() {
    let repo = copy_fixture("accent");
    let config = |light: &str| {
        format!("title = \"T\"\n\n[extra]\naccent_light = \"{light}\"\naccent_dark = \"#5fd0a5\"\n")
    };
    // No submodule: refused, with what to do.
    std::fs::write(repo.join("site/config.toml"), config("#0b6e4f")).unwrap();
    let err = gather(&options(&repo, "dev")).unwrap_err();
    assert_eq!(
        err,
        [
            "site/themes/site-theme is empty. Run: git submodule update --init site/themes/site-theme"
        ]
    );
    // With the theme's tokens: a weak colour is refused, a good one is written.
    std::fs::create_dir_all(repo.join("site/themes/site-theme/static")).unwrap();
    std::fs::write(
        repo.join("site/themes/site-theme/static/tokens.css"),
        THEME_TOKENS,
    )
    .unwrap();
    std::fs::write(repo.join("site/config.toml"), config("#6fbf9f")).unwrap();
    let err = gather(&options(&repo, "dev")).unwrap_err();
    assert!(err[0].starts_with("accent_light #6fbf9f on bg"), "{err:?}");
    assert!(!repo.join("site/static/accent.css").exists());
    std::fs::write(repo.join("site/config.toml"), config("#0a6a4c")).unwrap();
    gather(&options(&repo, "dev")).unwrap();
    let css = std::fs::read_to_string(repo.join("site/static/accent.css")).unwrap();
    assert!(
        css.contains(":root{--os-accent:#0a6a4c;--os-link:#0a6a4c;--os-focus:#0a6a4c;}"),
        "{css}"
    );
    assert!(css.contains(":root[data-theme=\"dark\"]{--os-accent:#5fd0a5;"));
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn a_shortcode_needs_literal_arguments() {
    let esc = |s: &str| escape_shortcodes(s).unwrap();
    for same in [
        "{{ foo(a=x.y) }}",
        "{{ foo(a=1, b=x) }}",
        "{% bar(a=b) %}",
        "{{ f(a=[1, x]) }}",
    ] {
        assert_eq!(esc(same), same);
    }
    for (text, escaped) in [
        (
            "{{ f(a=\"x\", b=1, c=-2.5, d=true) }}",
            "{{/* f(a=\"x\", b=1, c=-2.5, d=true) */}}",
        ),
        (
            "{{ f(a=[1, \"b\"], c='d') }}",
            "{{/* f(a=[1, \"b\"], c='d') */}}",
        ),
        ("{{ f(a=[]) }}", "{{/* f(a=[]) */}}"),
    ] {
        assert_eq!(esc(text), escaped);
    }
}

#[test]
fn a_definition_must_start_a_paragraph() {
    let map = map_with(Path::new("."));
    // Inside a paragraph, `[x]: ./b.md` is text; it is not a definition.
    let kept = "A line.\n[x]: ./nope.md\n";
    let out = map.rewrite(kept, Path::new("docs/a.md"), &outside).unwrap();
    assert_eq!(out, kept);
    // At the start of a paragraph it is one, and its link is rewritten.
    let out = map
        .rewrite(
            "A line.\n\n[x]: ./b.md#first\n",
            Path::new("docs/a.md"),
            &outside,
        )
        .unwrap();
    assert_eq!(out, "A line.\n\n[x]: @/start/b.md#first\n");
}

#[test]
fn every_document_of_the_repository_is_placed() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let nav = read_nav(&std::fs::read_to_string(repo.join("site/nav.toml")).unwrap()).unwrap();
    let docs = list_docs(repo).unwrap();
    assert!(docs.len() >= 37, "{} documents", docs.len());
    check_placement(&nav, &docs).unwrap();
}

/// The documents of the repository, as the WS1 acceptance reads them: a copy
/// of the repository's tree, built of links to its files, with `site/nav.toml`
/// of its own, and no submodule.
#[cfg(unix)]
#[test]
fn the_documents_of_the_repository_gather_with_no_broken_link() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let dir = std::env::temp_dir().join(format!("xtask-site-{}-real", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("site")).unwrap();
    for e in std::fs::read_dir(repo).unwrap().flatten() {
        let name = e.file_name();
        if !matches!(name.to_str(), Some("site" | "target" | ".git")) {
            std::os::unix::fs::symlink(e.path(), dir.join(&name)).unwrap();
        }
    }
    std::fs::copy(repo.join("site/nav.toml"), dir.join("site/nav.toml")).unwrap();
    gather(&options(&dir, "dev")).unwrap();
    let content = dir.join("site/content");
    let count = |d: &str| std::fs::read_dir(content.join(d)).unwrap().count();
    // Every document is a page: Every file of docs/, one of them held, one an alias,
    // and the landing page, changelog, security and hub.toml pages.
    assert_eq!(count("start"), 6, "the index and five pages");
    assert!(content.join("project/changelog/unreleased.md").is_file());
    assert!(content.join("reference/hub-toml.md").is_file());
    assert!(!content.join("reference/permissions.md").exists(), "held");
    let build = std::fs::read_to_string(dir.join("site/data/build.toml")).unwrap();
    assert!(build.starts_with("version = \"dev\""));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_changelog_version_over_the_budget_is_packed_into_pages() {
    let repo = copy_fixture("split");
    let mut o = options(&repo, "dev");
    // Nothing fits with another group: one page for each.
    o.changelog_budget = 0;
    gather(&o).unwrap();
    let read = |p: &str| std::fs::read_to_string(repo.join("site/content").join(p)).unwrap();
    let exists = |p: &str| repo.join("site/content").join(p).exists();

    assert!(!exists("project/changelog/unreleased.md"));
    let index = read("project/changelog/unreleased/_index.md");
    assert!(index.contains("title = \"Unreleased\""), "{index}");
    assert!(index.contains("sort_by = \"weight\""));
    let one = read("project/changelog/unreleased/part-1.md");
    assert!(one.contains("title = \"Part 1\""), "{one}");
    assert!(one.contains("description = \"One\""));
    assert!(one.contains("## One {#one}"), "{one}");
    assert!(one.contains("generated = \"This page is made from CHANGELOG.md"));
    assert!(one.contains("[the README](@/_index.md#status)"));
    assert!(read("project/changelog/unreleased/part-2.md").contains("weight = 20"));
    assert!(read("project/changelog/0-1-0/part-1.md").contains("description = \"Older\""));
    let list = read("project/changelog/_index.md");
    assert!(
        list.contains("- [Unreleased](@/project/changelog/unreleased/_index.md)"),
        "{list}"
    );
    assert!(list.contains("- [0.1.0](@/project/changelog/0-1-0/_index.md)"));

    // A link to a heading goes to the page that holds it.
    let known = read("start/known-limitations.md");
    assert!(
        known.contains("[the changelog](@/project/changelog/unreleased/part-1.md#one)"),
        "{known}"
    );
    let home = read("_index.md");
    assert!(
        home.contains("path = \"@/project/changelog/unreleased/part-1.md#one\""),
        "{home}"
    );
    assert!(
        home.contains("path = \"@/project/changelog/unreleased/part-2.md#two\""),
        "{home}"
    );

    // With room for both groups of "Unreleased", they share a page.
    std::fs::remove_dir_all(repo.join("site/content")).unwrap();
    o.changelog_budget = 1_500;

    std::fs::write(
        repo.join("CHANGELOG.md"),
        format!(
            "# Changelog\n\nIntro.\n\n## Unreleased\n\nWords.\n\n### One\n\n{a}\n### Two\n\n{a}\n### Three\n\n{b}\n### Four\n\nEnd.\n",
            a = "- one\n",
            b = (0..600).map(|n| format!("- line {n} with some words {}\n", n * 7919 % 1000)).collect::<String>()
        ),
    )
    .unwrap();
    std::fs::write(
        repo.join("README.md"),
        "# P\n\nLead.\n\n## Status\n\nx\n\n## Known limitations\n\nnone\n",
    )
    .unwrap();
    gather(&o).unwrap();
    let p1 = read("project/changelog/unreleased/part-1.md");
    assert!(
        p1.contains("## One {#one}") && p1.contains("## Two {#two}"),
        "{p1}"
    );
    assert!(!p1.contains("## Three"));
    assert!(read("project/changelog/unreleased/part-2.md").contains("## Three {#three}"));
    assert!(read("project/changelog/unreleased/part-3.md").contains("## Four {#four}"));
    assert!(
        read("project/changelog/unreleased/part-1.md").contains("description = \"One to Two\"")
    );
    std::fs::remove_dir_all(&repo).unwrap();
}

/// A document that links every heading of a changelog by its GitHub id.
fn links_to_every_heading(changelog: &str) -> String {
    let mut doc = String::from("# B doc\n\n## First\n\n");
    for h in headings(changelog) {
        doc.push_str(&format!("- [{}](../CHANGELOG.md#{})\n", h.id, h.id));
    }
    doc.push_str("\n## Second\n\nText.\n");
    doc
}

#[test]
fn every_heading_of_the_changelog_is_linked_by_its_github_id() {
    for budget in [1 << 20, 0] {
        let repo = copy_fixture("ids");
        // Repeated headings: GitHub numbers them across the whole file.
        let changelog = "# Changelog\n\nIntro.\n\n## Unreleased\n\n### Fixes\n\n#### Detail\n\nx\n\n#### Detail\n\ny\n\n## 0.1.0\n\n### Fixes\n\n#### Detail\n\nz\n";
        std::fs::write(repo.join("CHANGELOG.md"), changelog).unwrap();
        std::fs::write(
            repo.join("README.md"),
            "# P\n\nLead.\n\n## Status\n\nx\n\n## Known limitations\n\nnone\n",
        )
        .unwrap();
        std::fs::write(repo.join("docs/b.md"), links_to_every_heading(changelog)).unwrap();
        let mut o = options(&repo, "dev");
        o.changelog_budget = budget;
        gather(&o).unwrap();
        let all: Vec<String> = headings(changelog).into_iter().map(|h| h.id).collect();
        for id in [
            "changelog",
            "unreleased",
            "fixes",
            "fixes-1",
            "detail",
            "detail-1",
            "detail-2",
        ] {
            assert!(all.contains(&id.to_owned()), "{id}");
        }
        let read = |p: &str| std::fs::read_to_string(repo.join("site/content").join(p)).unwrap();
        let pages = if budget == 0 {
            read("project/changelog/0-1-0/part-1.md")
        } else {
            read("project/changelog/0-1-0.md")
        };
        // The second version's headings keep their numbers.
        assert!(pages.contains("## Fixes {#fixes-1}"), "{pages}");
        assert!(pages.contains("### Detail {#detail-2}"), "{pages}");
        let b = read("start/b.md");
        assert!(b.contains("(@/project/changelog/_index.md)"), "{b}");
        std::fs::remove_dir_all(&repo).unwrap();
    }
}

/// The repository's tree as links, with a `docs` of its own that holds one
/// more document, and a `site/nav.toml` that places it.
#[cfg(unix)]
fn real_repository_with(name: &str, extra_doc: &str) -> PathBuf {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let dir = std::env::temp_dir().join(format!("xtask-site-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("site")).unwrap();
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    for e in std::fs::read_dir(repo).unwrap().flatten() {
        let n = e.file_name();
        if !matches!(n.to_str(), Some("site" | "target" | ".git" | "docs")) {
            std::os::unix::fs::symlink(e.path(), dir.join(&n)).unwrap();
        }
    }
    for e in std::fs::read_dir(repo.join("docs")).unwrap().flatten() {
        std::os::unix::fs::symlink(e.path(), dir.join("docs").join(e.file_name())).unwrap();
    }
    std::fs::write(dir.join("docs/zz-links.md"), extra_doc).unwrap();
    let nav = std::fs::read_to_string(repo.join("site/nav.toml"))
        .unwrap()
        .replace(
            "  { doc = \"docs/status.md\", nav_title = \"Status\" },\n",
            "  { doc = \"docs/status.md\", nav_title = \"Status\" },\n  { doc = \"docs/zz-links.md\" },\n",
        );
    std::fs::write(dir.join("site/nav.toml"), nav).unwrap();
    dir
}

#[cfg(unix)]
#[test]
fn every_heading_of_the_real_changelog_is_linked_by_its_github_id() {
    let real =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../CHANGELOG.md"))
            .unwrap();
    for budget in [60 * 1024, 0] {
        let dir = real_repository_with("realids", &links_to_every_heading(&real));
        let mut o = options(&dir, "dev");
        o.changelog_budget = budget;
        gather(&o).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn the_landing_page_has_no_run_of_blank_lines() {
    let repo = copy_fixture("landing");
    gather(&options(&repo, "dev")).unwrap();
    let home = std::fs::read_to_string(repo.join("site/content/_index.md")).unwrap();
    assert!(!home.contains("\n\n\n"), "{home}");
    assert!(
        home.contains("lead. It has [a doc](@/start/a.md#local).\n\n## Status {#status}"),
        "{home}"
    );
    std::fs::remove_dir_all(&repo).unwrap();
}

mod build {
    use super::super::{tools, urls};
    use std::path::Path;
    use urls::{site_root, version_base};

    /// A host under the reserved test domain.
    const H: &str = "https://docs.example.test";

    fn repo_file(path: &str) -> String {
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path))
            .unwrap()
    }

    #[test]
    fn the_base_address_is_the_same_with_or_without_a_trailing_slash() {
        for raw in [format!("{H}/"), H.to_owned()] {
            assert_eq!(
                version_base(&site_root(&raw).unwrap(), "dev"),
                format!("{H}/dev/")
            );
        }
        assert_eq!(
            version_base(&site_root(&format!("{H}/openseat")).unwrap(), "0.1"),
            format!("{H}/openseat/0.1/")
        );
        assert_eq!(
            site_root(&format!("{H}/openseat//")).unwrap(),
            format!("{H}/openseat/")
        );
    }

    #[test]
    fn a_base_address_that_is_not_plain_https_is_refused() {
        let http = H.replacen("https://", "http://", 1);
        for raw in [
            String::new(),
            format!("{http}/"),
            format!("{H}/?a=1"),
            format!("{H}/#x"),
            format!("{H}/a b"),
            format!("{H}/'x"),
            format!("{H}/\"x"),
            format!("{H}/a\\b"),
            "https://".to_owned(),
            "https:///x".to_owned(),
            format!("{H}/a//b"),
        ] {
            assert!(site_root(&raw).is_err(), "{raw}");
        }
        assert!(
            site_root("")
                .unwrap_err()
                .contains("SITE_BASE_URL is not set")
        );
    }

    #[test]
    fn the_regular_expressions_match_their_own_address_only() {
        let text = urls::lines(&format!("{H}/open.seat"), "0.1").unwrap();
        assert!(text.contains(&format!("ROOT='{H}/open.seat/'\n")), "{text}");
        assert!(
            text.contains(&format!("BASE='{H}/open.seat/0.1/'\n")),
            "{text}"
        );
        assert!(
            text.contains("ROOT_RE='^https://docs\\.example\\.test/open\\.seat/'\n"),
            "{text}"
        );
        assert!(
            text.contains("BASE_RE='^https://docs\\.example\\.test/open\\.seat/0\\.1/'\n"),
            "{text}"
        );
        assert!(urls::lines(H, "a b").is_err());
        assert!(urls::lines(H, "").is_err());
    }

    /// The text of the workflow and the scripts, with the job each line is in.
    fn lines_with_jobs() -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        for file in [
            ".github/workflows/site.yml",
            "site/build.sh",
            "site/fetch-tools.sh",
            "site/rustdoc.sh",
        ] {
            let (mut in_jobs, mut job) = (false, String::new());
            for line in repo_file(file).lines() {
                if line.starts_with("jobs:") {
                    in_jobs = true;
                } else if in_jobs
                    && line.starts_with("  ")
                    && !line.starts_with("   ")
                    && line.trim_end().ends_with(':')
                    && !line.trim_start().starts_with('#')
                {
                    job = line.trim().trim_end_matches(':').to_owned();
                }
                out.push((file.to_owned(), job.clone(), line.to_owned()));
            }
        }
        out
    }

    #[test]
    fn the_site_workflow_compiles_nothing_of_the_hub() {
        let all = lines_with_jobs();
        assert!(all.iter().any(|(_, j, _)| j == "deploy"), "no job found");
        for (file, _, line) in &all {
            let code = line.split('#').next().unwrap_or("");
            if code.contains("cargo ") {
                assert!(
                    code.contains("cargo xtask site")
                        || (file == "site/rustdoc.sh" && code.contains("cargo doc")),
                    "{file}: {line}"
                );
            }
            if code.contains("runs-on:") {
                assert!(
                    !code.contains("self-hosted") && !code.contains("openseat-host"),
                    "{file}: {line}"
                );
            }
        }
    }

    #[test]
    fn only_the_deploy_job_may_write_to_pages() {
        for (file, job, line) in lines_with_jobs() {
            let code = line.split('#').next().unwrap_or("").to_owned();
            if code.contains("pages: write") || code.contains("id-token: write") {
                assert_eq!(job, "deploy", "{file}: {line}");
            }
        }
    }

    #[test]
    fn every_action_of_the_site_workflow_is_pinned_by_commit() {
        for line in repo_file(".github/workflows/site.yml").lines() {
            if let Some((_, rest)) = line.split_once("uses: ") {
                let (target, comment) = rest.split_once(" # ").expect(line);
                let sha = target.rsplit_once('@').expect(line).1;
                assert!(
                    sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                    "{line}"
                );
                assert!(comment.starts_with('v'), "{line}");
            }
        }
    }

    #[test]
    fn the_tools_file_pins_each_tool_by_version_and_sha256() {
        let text = tools::lines(&repo_file("site/tools.toml")).unwrap();
        let rows: Vec<Vec<&str>> = text.lines().map(|l| l.split('\t').collect()).collect();
        assert_eq!(
            rows.iter().map(|r| r[0]).collect::<Vec<_>>(),
            ["lychee", "pagefind", "zola"]
        );
        for r in rows {
            assert_eq!(r.len(), 5, "{r:?}");
            assert_eq!(r[3].len(), 64, "{r:?}");
            assert!(r[2].contains(r[1]), "the url names the version: {r:?}");
        }
        let bad = "[x]\nversion = \"1\"\nurl = \"http://h/a\"\nsha256 = \"abc\"\nmember = \"x\"\n";
        assert_eq!(tools::lines(bad).unwrap_err().len(), 2);
    }
}

#[test]
fn a_tag_deploys_and_a_deploy_is_never_cancelled() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows/site.yml"),
    )
    .unwrap();
    let deploy = text.split("\n  deploy:").nth(1).unwrap();
    let deploy = deploy.split("\n  external:").next().unwrap();
    assert!(!deploy.contains("ref_type"), "a tag must deploy");
    assert!(deploy.contains("needs: [assemble, a11y]"));
    assert!(deploy.contains("needs.a11y.result != 'failure'"));
    assert!(deploy.contains("cancel-in-progress: false"));
    // No concurrency before `jobs:`: it would cancel a running deploy.
    let head = text.split("\njobs:").next().unwrap();
    assert!(!head.contains("\nconcurrency:"));
}

mod versions {
    use super::super::versions::*;
    use std::path::Path;

    fn tag(name: &str, buildable: bool) -> Tag {
        Tag {
            name: name.to_owned(),
            buildable,
        }
    }

    const REPO: &str = "https://repo.example.test/owner/repo";

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-versions-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A version's built directory, holding only its home page.
    fn built_dir(out: &Path, v: &Versions) {
        for b in &v.built {
            std::fs::create_dir_all(out.join(&b.id)).unwrap();
            std::fs::write(out.join(&b.id).join("index.html"), "x").unwrap();
        }
    }

    #[test]
    fn the_newest_patch_of_the_five_newest_minors_is_built() {
        let tags: Vec<Tag> = [
            "v0.1.0",
            "v0.1.2",
            "v0.2.0",
            "v0.3.0",
            "v0.4.0",
            "v0.5.0",
            "v0.6.0",
            "v0.6.1",
            "v0.7.0-rc.1",
            "v0.10.0",
            "v1",
        ]
        .iter()
        .map(|n| tag(n, true))
        .chain([tag("v0.0.9", false)])
        .collect();
        let v = select(&tags, REPO, "abc123");
        let ids: Vec<&str> = v.built.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["dev", "0.10", "0.6", "0.5", "0.4", "0.3"]);
        assert_eq!(v.built[0].git_ref, "abc123");
        assert_eq!(v.built[2].git_ref, "refs/tags/v0.6.1");
        let older: Vec<&str> = v.older.iter().map(|o| o.0.as_str()).collect();
        assert_eq!(older, ["0.2", "0.1", "0.0"]);
        assert_eq!(v.older[1].1, format!("{REPO}/tree/v0.1.2/docs"));
        assert_eq!(v.newest(), Some("0.10"));
        assert!(matrix(&v).starts_with(
            "{\"include\":[{\"id\":\"dev\",\"ref\":\"abc123\",\"api\":true,\"api_in\":\"0.10\"},{\"id\":\"0.10\",\"ref\":\"refs/tags/v0.10.0\",\"api\":true,\"api_in\":\"0.10\"},{\"id\":\"0.6\",\"ref\":\"refs/tags/v0.6.1\",\"api\":false,\"api_in\":\"0.10\"}"
        ));
    }

    #[test]
    fn only_dev_and_the_newest_release_publish_the_api() {
        // No release: dev alone, and the API is read there.
        let v = select(&[], REPO, "abc123");
        assert!(v.has_api("dev"));
        assert_eq!(v.api_home(), "dev");
        assert_eq!(
            matrix(&v),
            "{\"include\":[{\"id\":\"dev\",\"ref\":\"abc123\",\"api\":true,\"api_in\":\"dev\"}]}"
        );
        // One release: both have it.
        let v = select(&[tag("v0.1.0", true)], REPO, "abc123");
        assert!(v.has_api("dev") && v.has_api("0.1"));
        // Several: the newest minor only, whatever the order of the tags.
        let v = select(
            &[
                tag("v0.2.0", true),
                tag("v0.10.1", true),
                tag("v0.3.0", true),
            ],
            REPO,
            "abc123",
        );
        let flags: Vec<(String, bool)> = v
            .built
            .iter()
            .map(|b| (b.id.clone(), v.has_api(&b.id)))
            .collect();
        assert_eq!(
            flags,
            [
                ("dev".to_owned(), true),
                ("0.10".to_owned(), true),
                ("0.3".to_owned(), false),
                ("0.2".to_owned(), false),
            ]
        );
        assert_eq!(matrix(&v).matches("\"api\":true").count(), 2);
        assert_eq!(matrix(&v).matches("\"api\":false").count(), 2);
        assert_eq!(matrix(&v).matches("\"api_in\":\"0.10\"").count(), 4);
        // A version that is not built has none.
        assert!(!v.has_api("0.1"));
    }

    #[test]
    fn a_tag_that_cannot_build_a_release_is_only_linked() {
        let v = select(&[tag("v0.1.0", false)], REPO, "abc123");
        assert_eq!(v.built.len(), 1);
        assert_eq!(v.older.len(), 1);
    }

    #[test]
    fn before_the_first_release_the_matrix_is_dev_and_the_root_sends_to_dev() {
        let v = select(&[], REPO, "abc123");
        assert_eq!(
            matrix(&v),
            "{\"include\":[{\"id\":\"dev\",\"ref\":\"abc123\",\"api\":true,\"api_in\":\"dev\"}]}"
        );
        assert_eq!(v.newest(), None);
        assert!(versions_json(&v).starts_with("{\"newest\":null,\"versions\":[{\"id\":\"dev\""));
        let out = scratch("dev");
        built_dir(&out, &v);
        assemble(&out, &v, "https://docs.example.test/").unwrap();
        for f in ["index.html", "latest/index.html"] {
            let s = std::fs::read_to_string(out.join(f)).unwrap();
            assert!(
                s.contains("url=https://docs.example.test/dev/\""),
                "{f}: {s}"
            );
        }
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn the_root_sends_to_the_newest_release() {
        let v = select(&[tag("v0.1.0", true), tag("v0.2.3", true)], REPO, "abc123");
        let out = scratch("newest");
        built_dir(&out, &v);
        assemble(&out, &v, "https://docs.example.test/").unwrap();
        let s = std::fs::read_to_string(out.join("index.html")).unwrap();
        assert!(s.contains("url=https://docs.example.test/0.2/\""), "{s}");
        assert!(
            s.contains("<a href=\"https://docs.example.test/0.2/\">"),
            "{s}"
        );
        let j = std::fs::read_to_string(out.join("versions.json")).unwrap();
        assert!(
            j.starts_with("{\"newest\":\"0.2\",\"versions\":[{\"id\":\"dev\""),
            "{j}"
        );
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_version_that_was_not_built_fails_the_assembly() {
        let v = select(&[tag("v0.1.0", true)], REPO, "abc123");
        let out = scratch("missing");
        built_dir(&out, &v);
        std::fs::remove_dir_all(out.join("0.1")).unwrap();
        let e = assemble(&out, &v, "https://docs.example.test/").unwrap_err();
        assert!(e.to_string().contains("version 0.1 was not built"), "{e}");
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn the_root_404_names_every_version_without_scripts() {
        let v = select(&[tag("v0.1.0", true), tag("v0.0.5", false)], REPO, "abc123");
        let out = scratch("n404");
        built_dir(&out, &v);
        assemble(&out, &v, "https://docs.example.test/").unwrap();
        let s = std::fs::read_to_string(out.join("404.html")).unwrap();
        for id in ["dev", "0.1"] {
            assert!(
                s.contains(&format!("<a href=\"https://docs.example.test/{id}/\">")),
                "{id}: {s}"
            );
        }
        assert!(
            s.contains(&format!("<a href=\"{REPO}/tree/v0.0.5/docs\">")),
            "{s}"
        );
        assert!(s.contains("Content-Security-Policy"));
        assert!(s.contains("script-src 'self' 'wasm-unsafe-eval'"));
        for line in s.lines().filter(|l| l.contains("<script")) {
            assert!(line.contains(" src=\""), "an inline script: {line}");
        }
        assert!(!s.contains(" style=\"") && !s.contains("<style"));
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_single_artifact_unpacked_without_its_folder_is_found() {
        // With one artifact, the download step unpacks it into the folder itself.
        let plan = select(&[], REPO, "abc123");
        let arts = scratch("arts-flat");
        let out = scratch("arts-flat-out");
        let d = arts.join("dev");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), "x").unwrap();
        let (v, dropped) = collect(&plan, &arts, &out).unwrap();
        assert!(dropped.is_empty());
        assert_eq!(v.built.len(), 1);
        assert!(out.join("dev/index.html").is_file());
        for d in [arts, out] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_release_that_failed_to_build_is_left_out_and_linked() {
        let plan = select(&[tag("v0.1.0", true), tag("v0.2.0", true)], REPO, "abc123");
        let arts = scratch("arts");
        let out = scratch("arts-out");
        for id in ["dev", "0.1"] {
            let d = arts.join(format!("site-{id}")).join(id);
            std::fs::create_dir_all(d.join("sub")).unwrap();
            std::fs::write(d.join("index.html"), "x").unwrap();
            std::fs::write(d.join("sub/a.html"), "y").unwrap();
        }
        // 0.2 has no artifact: its build failed.
        let (v, dropped) = collect(&plan, &arts, &out).unwrap();
        assert_eq!(dropped, ["0.2"]);
        let ids: Vec<&str> = v.built.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["dev", "0.1"]);
        assert_eq!(
            v.older,
            [("0.2".to_owned(), format!("{REPO}/tree/v0.2.0/docs"))]
        );
        assert!(out.join("0.1/sub/a.html").is_file());
        assemble(&out, &v, "https://docs.example.test/").unwrap();
        let j = std::fs::read_to_string(out.join("versions.json")).unwrap();
        assert!(
            j.contains("\"newest\":\"0.1\"") && j.contains("\"id\":\"0.2\",\"url\""),
            "{j}"
        );
        // dev missing: nothing is published.
        std::fs::remove_dir_all(arts.join("site-dev")).unwrap();
        let e = collect(&plan, &arts, &scratch("arts-out2")).unwrap_err();
        assert!(e.contains("dev was not built"), "{e}");
        for d in [arts, out] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn the_plan_survives_its_json() {
        let v = select(&[tag("v0.1.0", true), tag("v0.0.1", false)], REPO, "abc123");
        let back = plan_from_json(&plan_json(&v)).unwrap();
        assert_eq!(back, v);
        assert!(plan_from_json("{}").is_err());
    }
}

#[test]
fn the_accessibility_job_blocks_a_tag_and_reports_on_main() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows/site.yml"),
    )
    .unwrap();
    let job = text.split("\n  a11y:").nth(1).unwrap();
    let job = job.split("\n  deploy:").next().unwrap();
    assert!(job.contains("continue-on-error: ${{ !startsWith(github.ref, 'refs/tags/') }}"));
    assert!(job.contains("needs: [versions, build]"));
    // Not on a push to `main`: once a week, by hand, and on a tag.
    assert!(job.contains(
        "(github.event_name != 'push' || startsWith(github.ref, 'refs/tags/'))"
    ));
    // One artifact by name is unpacked into `path` itself.
    assert!(job.contains("name: site-dev"));
    // `tee` must not hide a failure.
    assert!(job.contains("shell: bash"));
    assert!(job.contains("checks/a11y.mjs"));
    assert!(job.contains("playwright@1.63.0"));
    // The 404 page is a file of the site; a path nobody serves is a failure of the check.
    assert!(job.contains("dev/404.html") && !job.contains("no-such-page"));
    // No write permission.
    assert!(!job.contains("write"));
}

#[test]
fn the_landing_page_has_three_entry_points_with_a_sentence_each() {
    let config: toml::Table =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../site/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
    let entries = config["extra"]["entry_points"].as_array().unwrap();
    let titles: Vec<&str> = entries
        .iter()
        .map(|e| e["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Install", "Content types", "Troubleshooting"]);
    for e in entries {
        assert!(e["path"].as_str().unwrap().starts_with("@/"));
        assert!(e["text"].as_str().unwrap().ends_with('.'));
    }
}

/// A copy of the fixture whose navigation places the Rust API page.
fn repository_with_rust_api(name: &str) -> PathBuf {
    let repo = copy_fixture(name);
    let nav = repo.join("site/nav.toml");
    let text = std::fs::read_to_string(&nav).unwrap();
    let text = text.replace(
        "  { special = \"security\" },",
        "  { special = \"security\" },\n  { special = \"rust-api\" },",
    );
    assert!(text.contains("rust-api"));
    std::fs::write(&nav, text).unwrap();
    repo
}

#[test]
fn the_rust_api_page_links_every_crate_when_present() {
    let repo = repository_with_rust_api("rustapi-present");
    std::fs::write(
        repo.join("crates/openseat-types/Cargo.toml"),
        "[package]\nname = \"openseat-types\"\n",
    )
    .unwrap();
    let docs = repo.join("rustdoc");
    for c in ["openseat_types", "not_a_crate"] {
        std::fs::create_dir_all(docs.join(c)).unwrap();
        std::fs::write(docs.join(c).join("index.html"), "x").unwrap();
    }
    std::fs::write(docs.join("COMMIT"), "0123456789abcdef0123\n").unwrap();
    let mut o = options(&repo, "0.2");
    o.site_root = Some("https://docs.example.test/".to_owned());
    o.rust_dir = Some(docs);
    gather(&o).unwrap();
    let page = std::fs::read_to_string(repo.join("site/content/project/rust-api.md")).unwrap();
    assert!(page.contains("from 0123456789ab."), "{page}");
    assert!(
        page.contains(
            "- [`openseat_types`](https://docs.example.test/0.2/api/openseat_types/index.html)"
        ),
        "{page}"
    );
    assert!(
        !page.contains("not_a_crate"),
        "only crates of the workspace: {page}"
    );
    assert!(page.contains("is made from the rustdoc"), "{page}");
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn the_rust_api_page_says_when_it_is_absent() {
    for (version, sentence) in [
        (
            "dev",
            "The API documentation of `dev` is built every week, and it is not there yet.",
        ),
        (
            "0.1",
            "The API documentation is not built for this version.",
        ),
    ] {
        let repo = repository_with_rust_api("rustapi-absent");
        gather(&options(&repo, version)).unwrap();
        let page = std::fs::read_to_string(repo.join("site/content/project/rust-api.md")).unwrap();
        assert!(page.contains(sentence), "{version}: {page}");
        assert!(
            !page.contains("/api/"),
            "no link to files that are not there: {page}"
        );
        std::fs::remove_dir_all(&repo).unwrap();
    }
    // A version that does not publish the API says so, and links to the
    // version that does: not the "not built" wording.
    for (home, name) in [
        ("0.3", "the newest release, 0.3"),
        ("dev", "the development version"),
    ] {
        let repo = repository_with_rust_api("rustapi-elsewhere");
        let mut o = options(&repo, "0.1");
        o.site_root = Some("https://docs.example.test/".to_owned());
        o.api_in = Some(home.to_owned());
        gather(&o).unwrap();
        let page = std::fs::read_to_string(repo.join("site/content/project/rust-api.md")).unwrap();
        assert!(
            page.contains("API documentation is published only for the development version and the newest release"),
            "{page}"
        );
        assert!(
            page.contains(&format!(
                "[API documentation of {name}](https://docs.example.test/{home}/project/rust-api/)"
            )),
            "{page}"
        );
        assert!(!page.contains("not built"), "{page}");
        assert!(!page.contains("not there yet"), "{page}");
        std::fs::remove_dir_all(&repo).unwrap();
    }
    // A directory with no crate of the workspace is as good as none.
    let repo = repository_with_rust_api("rustapi-empty");
    let docs = repo.join("rustdoc");
    std::fs::create_dir_all(&docs).unwrap();
    let mut o = options(&repo, "0.1");
    o.rust_dir = Some(docs);
    gather(&o).unwrap();
    let page = std::fs::read_to_string(repo.join("site/content/project/rust-api.md")).unwrap();
    assert!(page.contains("not built for this version"), "{page}");
    std::fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn rustdoc_is_built_only_when_the_cache_lacks_it_and_never_blocks() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows/site.yml"),
    )
    .unwrap();
    // `SITE_API_IN` is set only where `api` is false. `a && '' || b` is
    // always `b` in a GitHub expression (`''` is false), so the condition
    // comes first.
    assert!(
        text.contains("SITE_API_IN: ${{ !matrix.api && matrix.api_in || '' }}"),
        "SITE_API_IN must be empty on a version that publishes its API"
    );
    // The steps of the workflow, each from its `- ` line to the next.
    let mut steps: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with("      - ") {
            steps.push(String::new());
        }
        if let Some(last) = steps.last_mut() {
            last.push_str(line);
            last.push('\n');
        }
    }
    let builders: Vec<&String> = steps
        .iter()
        .filter(|s| s.contains("site/rustdoc.sh \""))
        .collect();
    assert_eq!(builders.len(), 1, "one step builds the rustdoc");
    let step = builders[0];
    assert!(
        step.contains("steps.rustdoc-cache.outputs.cache-hit != 'true'"),
        "{step}"
    );
    assert!(step.contains("continue-on-error: true"), "{step}");
    // The key, the restore, the build and the save are all skipped on a
    // version that publishes no API.
    for name in [
        "The key of the rustdoc cache",
        "Restore the rustdoc",
        "Build the rustdoc of this version",
        "Keep the rustdoc of this version",
    ] {
        let s = steps
            .iter()
            .find(|s| s.contains(&format!("- name: {name}")))
            .unwrap_or_else(|| panic!("no step {name}"));
        assert!(s.contains("matrix.api"), "{name}: {s}");
    }
    // A push to `main` never builds it.
    assert!(
        step.contains(
            "github.event_name != 'push' || (github.ref_type == 'tag' && matrix.id == steps.rustdoc-key.outputs.tag_minor)"
        ),
        "{step}"
    );
    // The build of the site does not wait for the build of the rustdoc, and neither does the deploy.
    let after = text.split("\n  assemble:").nth(1).unwrap();
    assert!(!after.contains("rustdoc.sh"));
    // The key holds everything the output depends on.
    for f in [
        "Cargo.lock",
        "rust-toolchain.toml",
        "crates/**/Cargo.toml",
        "site/rustdoc.sh",
        "site/rustdoc-bar.html.in",
        "site/rustdoc-bar.css",
    ] {
        assert!(text.contains(&format!("'{f}'")), "the cache key lacks {f}");
    }
    // The bar carries no inline style: the pages' own policy may change.
    let bar = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../site/rustdoc-bar.html.in"),
    )
    .unwrap();
    assert!(!bar.contains("style="), "{bar}");
    // Only the build job writes the cache.
    assert_eq!(text.matches("actions/cache/save@").count(), 1);
}
