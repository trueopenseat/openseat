use super::links::PageMap;
use super::markdown::*;
use super::nav::{check_placement, read_nav};
use super::{Options, gather};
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
    assert_eq!(nav.sections.len(), 2);
    assert_eq!(nav.sections[0].pages.len(), 2);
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
    assert!(generated_page.contains("generated = true"));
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
    assert_eq!(err.len(), 3, "{err:?}");
    assert!(
        err.iter()
            .all(|p| p.starts_with("docs/a.md:3:") || p.starts_with("docs/b.md:3:")),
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
