//! The rule has its own tests: ways around it, each of which is refused at the
//! door that is meant for it, and the real sources, which pass.

use super::view::{ATTRIBUTES, SVG_ATTRIBUTES, SVG_TAGS, TAGS};
use super::*;
use crate::dashboard::repository;
use crate::dashboard::tests::empty;
use std::collections::BTreeSet;
use std::os::unix::fs::symlink;

fn real() -> BTreeMap<String, String> {
    files::read(&repository().unwrap().join("dashboard")).unwrap()
}

/// The problems when `file` holds `text` as well, at its end.
fn with(file: &str, text: &str) -> Vec<Problem> {
    let mut sources = real();
    let source = sources.entry(file.to_owned()).or_default();
    source.push('\n');
    source.push_str(text);
    check_sources(&sources).err().unwrap_or_default()
}

/// Each case that is not refused at its door and for its reason.
#[derive(Default)]
struct Missed(Vec<String>);

impl Missed {
    fn refused(&mut self, door: Door, file: &str, text: &str, why: &str) {
        let problems = with(file, text);
        let found = problems
            .iter()
            .any(|p| p.door == door && p.file == file && p.what.contains(why));
        if !found {
            self.0.push(format!(
                "{text}\n  not at {door:?} for `{why}`: {problems:?}"
            ));
        }
    }
}

impl Drop for Missed {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(self.0.is_empty(), "not refused:\n{}", self.0.join("\n"));
        }
    }
}

const SCREEN: &str = "app/src/screens/space.rs";

#[test]
fn the_real_sources_pass_and_were_read() {
    let read = check(&repository().unwrap().join("dashboard")).unwrap();
    assert!(read.files >= 4 && read.tokens > 500, "{read:?}");
    // Every module has its file, and every file is a module of one.
    let sources = real();
    let mut named = BTreeSet::new();
    for (file, text) in sources.iter().filter(|(f, _)| f.ends_with(".rs")) {
        let dir = ["lib.rs", "mod.rs"]
            .iter()
            .find_map(|root| file.strip_suffix(root))
            .map_or_else(|| file.replace(".rs", "/"), str::to_owned);
        for three in tokens::read(text).unwrap().windows(3) {
            let [a, tokens::Token::Name(name), tokens::Token::Sign(';')] = three else {
                continue;
            };
            if a.to_string() == "mod" {
                let paths = [format!("{dir}{name}.rs"), format!("{dir}{name}/mod.rs")];
                let found = paths.into_iter().find(|p| sources.contains_key(p));
                named.insert(found.unwrap_or_else(|| panic!("{file}: no file for `{name}`")));
            }
        }
    }
    let there: BTreeSet<String> = sources
        .into_keys()
        .filter(|f| f.contains("/src/") && f.ends_with(".rs") && !f.ends_with("/lib.rs"))
        .collect();
    assert_eq!(named, there);
}

#[test]
fn each_evasion_is_refused() {
    let mut missed = Missed::default();
    use Door::{Attributes, Macros, Names, Small, Spelling};
    for (door, text, why) in [
        // Macros.
        (
            Macros,
            "fn f() { leptos::prelude::view! { <p/> } }",
            "`view!`",
        ),
        (Macros, "fn f() { view! { <p/> } }", "`view!`"),
        (Macros, "fn f() { template! { <p/> } }", "`template!`"),
        (Macros, "fn f() { html! { <p/> } }", "`html!`"),
        (Macros, "fn f() { std::format!(\"\") }", "`format!`"),
        (
            Macros,
            "macro_rules! v { ($($t:tt)*) => { leptos::prelude::view! { $($t)* } }; }",
            "macro_rules",
        ),
        (Macros, "include!(\"x.inc\");", "`include!`"),
        (
            Macros,
            "const A: &str = include_str!(\"x\");",
            "`include_str!`",
        ),
        (
            Macros,
            "const A: &str = concat!(\"ev\", \"al\");",
            "`concat!`",
        ),
        (Macros, "const A: &str = stringify!(eval);", "`stringify!`"),
        (Macros, "const A: &str = env!(\"HOME\");", "`env!`"),
        (Macros, "fn f() { vec![view! { <p/> }]; }", "`view!`"),
        // Attributes.
        (Attributes, "#[path = \"../../x.txt\"] mod x;", "path"),
        (
            Attributes,
            "#[cfg_attr(all(), path = \"x.txt\")] mod x;",
            "cfg_attr",
        ),
        (Attributes, "#[cfg(not(test))] mod x {}", "cfg"),
        (Attributes, "#[macro_use] mod x {}", "macro_use"),
        (Attributes, "#[component] fn X() {}", "component"),
        (Attributes, "#[server] fn x() {}", "server"),
        (Attributes, "#[allow(unsafe_code)] fn x() {}", "allow"),
        (Attributes, "#[derive(Other)] struct X;", "derive"),
        (
            Attributes,
            "#[serde(deserialize_with = \"js_sys::eval\")] struct X;",
            "serde",
        ),
        (
            Attributes,
            "#[serde(default = \"start\")] struct X;",
            "serde",
        ),
        (Attributes, "#[serde(remote = \"X\")] struct Y;", "serde"),
        (Attributes, "#[doc = include_str!(\"x\")] struct X;", "doc"),
        (
            Attributes,
            "#[wasm_bindgen] pub fn more() {}",
            "wasm_bindgen",
        ),
        (
            Attributes,
            "#[wasm_bindgen(inline_js = \"export function f() {}\")] struct X;",
            "inline_js",
        ),
        (
            Attributes,
            "#[wasm_bindgen(module = \"/x.js\")] struct X;",
            "module",
        ),
        (
            Attributes,
            "#[wasm_bindgen::prelude::wasm_bindgen] pub fn start() {}",
            "wasm_bindgen",
        ),
        // Spelling.
        (Spelling, "fn f() { r#eval() }", "r#eval"),
        (Spelling, "fn \u{435}val() {}", "spelt oddly"),
        (Spelling, "extern \"C\" { fn f(); }", "`extern`"),
        (Spelling, "extern crate leptos as l;", "`extern`"),
        (Spelling, "fn f() { unsafe { g() } }", "`unsafe`"),
        (Spelling, "pub macro m() {}", "`macro`"),
        (Spelling, "const A: &str = \"java\\x73cript\";", "hides"),
        (Spelling, "const A: &str = \"\\\\\\u{65}val\";", "hides"),
        (Spelling, "const A: &str = \"java\\\n  script\";", "hides"),
        (Spelling, "fn f( {", "not Rust"),
        // Names, and the ways to another name.
        (Names, "use js_sys::Reflect as R;", "`Reflect`"),
        (Names, "use js_sys::Reflect as R;", "`js_sys`"),
        (
            Names,
            "use leptos::prelude::view as format;",
            "another name",
        ),
        (
            Names,
            "use leptos::{prelude::{view as vec}};",
            "another name",
        ),
        (Names, "use leptos::html;", "of `leptos`"),
        (
            Names,
            "use leptos::{mount::mount_to, web_sys};",
            "of `leptos`",
        ),
        (Names, "use leptos::*;", "of `leptos`"),
        (Names, "use leptos;", "of `leptos`"),
        (Names, "fn f(v: V) { v.inner_html(\"\") }", "`inner_html`"),
        (
            Names,
            "fn f(v: V) { v.prop(\"outerHTML\", \"\") }",
            "`outerHTML`",
        ),
        (Names, "fn f(v: V) { v.attr(\"a\", \"\") }", "`.attr()`"),
        (
            Names,
            "fn f(v: V) { v.prop::<A>(\"a\", \"\") }",
            "`.prop()`",
        ),
        (Names, "fn f(v: V) { v.style(\"a\") }", "`.style()`"),
        (Names, "fn f(v: V) { v.href(\"a\") }", "`.href()` with"),
        (
            Names,
            "impl X { fn href(&self) -> String { self.0.clone() } }",
            "`fn href`",
        ),
        (Names, "fn f() { document() }", "`document`"),
        (Names, "fn f() { window().open() }", "`window`"),
        (Names, "fn f(w: W) { w.open() }", "`.open()`"),
        (
            Names,
            "fn f(e: E) { e.unchecked_into() }",
            "`unchecked_into`",
        ),
        (Names, "const A: &str = \"JavaScript: x\";", "`javascript:`"),
        (Names, "const A: &str = \"data:text/plain,\";", "`data:`"),
        (Names, "const A: &str = \"blob:x\";", "`blob:`"),
        // Small.
        (Small, "fn f<T>(t: T) {}", "(`T`)"),
        (Small, "fn f<'a, T: 'a>(t: &'a T) {}", "(`T`)"),
        (Small, "struct S<const N: usize>;", "parameter for a type"),
        (Small, "impl<T> S for T {}", "(`T`)"),
        (Small, "fn f(t: impl Fn()) {}", "`impl`"),
        (Small, "fn f() { SystemTime::now() }", "`SystemTime`"),
        (Small, "fn f() { Instant::now() }", "`Instant`"),
        (Small, "fn f() { JobId::new() }", "`JobId::new()`"),
        (Small, "fn f() { Uuid::now_v7() }", "`now_v7`"),
        (Small, "#[derive(Deserialize)] struct S;", "`Deserialize`"),
        (
            Small,
            "fn f() { serde_json::from_str(\"\") }",
            "`serde_json`",
        ),
    ] {
        missed.refused(door, SCREEN, text, why);
    }
    // In the files that may do more, the rest is refused all the same.
    missed.refused(
        Macros,
        "app/src/ui.rs",
        "macro_rules! ui { ($($v:tt)*) => { ::leptos::prelude::view! { $($v)* } }; }",
        "macro_rules",
    );
    missed.refused(
        Attributes,
        "app/src/lib.rs",
        "#[wasm_bindgen] pub fn start() {}",
        "wasm_bindgen",
    );
    missed.refused(
        Names,
        "core/src/text.rs",
        "fn f() { web_sys::window() }",
        "`web_sys`",
    );
    missed.refused(
        Names,
        "app/src/ui.rs",
        "fn f(e: E) { e.set_inner_html(\"\") }",
        "`set_inner_html`",
    );
    missed.refused(
        Names,
        "app/tests/x.rs",
        "#[cfg(test)] mod t { fn f() { Reflect::set() } }",
        "`Reflect`",
    );
}

/// The words of §3.4, each written here once more.
#[test]
fn each_word_of_the_design_is_refused_as_code_and_in_a_text() {
    let mut missed = Missed::default();
    for word in "set_timeout_with_callback set_timeout_with_str set_interval_with_str event_source \
         xml_http_request send_beacon post_message css_text adopted_style_sheets srcdoc srcset \
         form_action create_element_ns set_attribute_ns set_attribute_node set_attribute_node_ns \
         create_attribute insert_adjacent_element insert_adjacent_text insert_adjacent_html \
         define_property set_prototype_of web_socket service_worker import_scripts inner_html \
         outer_html set_html_unsafe create_contextual_fragment create_html_document DomParser \
         eval Function inline_js js_name Reflect HtmlDocument create_object_url local_storage \
         session_storage replace_state JsCast dyn_into unchecked_into \
         innerHTML outerHTML insertAdjacentHTML setHTMLUnsafe DOMParser srcdoc setTimeout \
         XMLHttpRequest WebSocket EventSource SharedWorker localStorage sessionStorage \
         postMessage cssText constructor __proto__"
        .split_whitespace()
    {
        for text in [
            format!("fn f() {{ {word}() }}"),
            format!("use x::{word};"),
            format!("fn f(x: X) {{ x.{word} }}"),
            format!("const A: &str = \"x::{word}\";"),
        ] {
            missed.refused(Door::Names, SCREEN, &text, word);
        }
    }
    // Words of a sentence: refused as code alone.
    for word in "domain cookie window document fetch Request history location worker set_href open"
        .split_whitespace()
    {
        missed.refused(
            Door::Names,
            SCREEN,
            &format!("fn f(x: X) {{ x.{word}() }}"),
            word,
        );
        if word != "set_href" {
            let sentence = format!("const A: &str = \"The {word} is there.\";");
            assert_eq!(with(SCREEN, &sentence), [], "{word}");
        }
    }
}

fn screen(view: &str) -> String {
    format!("fn screen() {{ ui! {{ {view} }} }}")
}

#[test]
fn each_evasion_in_a_view_is_refused() {
    let mut missed = Missed::default();
    for (view, why) in [
        ("<script>\"x\"</script>", "the tag `script`"),
        ("<p><iframe/></p>", "the tag `iframe`"),
        ("<svg/>", "the tag `svg`"),
        ("<my-tag/>", "the tag `my`"),
        ("<html::p/>", "`:` where an attribute"),
        ("<Form/>", "the component `Form`"),
        ("<ActionForm action=x/>", "the component `ActionForm`"),
        ("<p inner_html=x/>", "`inner_html`"),
        ("<p innerHTML=x/>", "`innerHTML`"),
        ("<p style=\"color:red\"/>", "`style`"),
        ("<p style:color=\"red\"/>", "`style:color`"),
        ("<p class:big=true/>", "`class:big`"),
        ("<p prop:outerHTML=x/>", "`prop:outerHTML`"),
        ("<input bind:value=x/>", "`bind:value`"),
        ("<input prop:value=x/>", "`prop:value`"),
        ("<p attr:style=x/>", "`attr:style`"),
        ("<p attr:{name}=x/>", "spread"),
        ("<p use:directive/>", "`use:directive`"),
        ("<p {..attrs}/>", "spread"),
        ("<p>{..attrs}</p>", "spread"),
        ("<Show {..attrs}/>", "spread"),
        ("<Show when=x attr:href=y/>", "`attr:href`"),
        ("<Show when=x on:click:capture=y/>", "on an element"),
        ("<p on:click=f/>", "`on:click`"),
        ("<p on:click:undelegated=f/>", "`on:click:undelegated`"),
        ("<p on:{event}=f/>", "spread"),
        ("<p onclick=\"x\"/>", "`onclick`"),
        ("<p src=\"x\"/>", "`src`"),
        ("<p viewBox=\"0 0 1 1\"/>", "`viewBox`"),
        ("<p id=a.b/>", "`.` where an attribute"),
        ("<p id=f(x)/>", "`(` where an attribute"),
        ("<p id=(a, b)/>", "the value of `id`"),
        ("<p id=-1/>", "the value of `id`"),
        ("<a href=\"https://example.org\"/>", "`href`"),
        ("<a href=\"//example.org\"/>", "`href`"),
        ("<a href=address/>", "`href`"),
        ("<a href={address}/>", "`href`"),
        ("<a href={format!(\"x\").href()}/>", "`href`"),
        ("<a href={(f)(x).href()}/>", "`href`"),
        ("text", "`text` where a tag"),
        ("class = \"x\", <p/>", "`class` where a tag"),
        ("<!DOCTYPE>", "without a plain name"),
        ("<p", "its end"),
        ("<p>{ui! { <script/> }}</p>", "the tag `script`"),
        ("<p title={ui! { <script/> }}/>", "the tag `script`"),
    ] {
        missed.refused(Door::Views, SCREEN, &screen(view), why);
    }
    for tag in ["table", "form", "fieldset", "select", "dialog"] {
        let view = screen(&format!("<{tag}/>"));
        missed.refused(Door::Small, SCREEN, &view, tag);
        assert_eq!(with("app/src/kit/one.rs", &view), []);
    }
}

#[test]
fn a_manifest_that_is_not_the_one_we_know_is_refused() {
    for (file, a, b, why) in [
        (
            "Cargo.toml",
            "\"app\"]",
            "\"app\", \"more\"]",
            "workspace.members",
        ),
        (
            "Cargo.toml",
            "\"csr\"",
            "\"csr\", \"nightly\"",
            "workspace.dependencies.leptos.features",
        ),
        (
            "Cargo.toml",
            "\"=0.2.130\"",
            "\"0.2\"",
            "workspace.dependencies.wasm-bindgen",
        ),
        (
            "Cargo.toml",
            "leptos = {",
            "leptos = { package = \"other\",",
            "leptos.package",
        ),
        (
            "Cargo.toml",
            "\"forbid\"",
            "\"allow\"",
            "workspace.lints.rust.unsafe_code",
        ),
        (
            "Cargo.toml",
            "lto = true",
            "lto = false",
            "profile.release.lto",
        ),
        (
            "Cargo.toml",
            "[profile",
            "[patch.crates-io]\nleptos = { path = \"x\" }\n[profile",
            "`patch`",
        ),
        (
            "Cargo.toml",
            "path = \"core\"",
            "path = \"../core\"",
            "dashboard-core.path",
        ),
        (
            "app/Cargo.toml",
            "license",
            "build = \"x.rs\"\nlicense",
            "package.build",
        ),
        (
            "app/Cargo.toml",
            "[lib]",
            "[lib]\npath = \"x.rs\"",
            "lib.path",
        ),
        (
            "app/Cargo.toml",
            "[lib]",
            "[features]\nx = []\n[lib]",
            "`features`",
        ),
        (
            "app/Cargo.toml",
            "[lib]",
            "[build-dependencies]\nx = \"1\"\n[lib]",
            "`build-dependencies`",
        ),
        (
            "app/Cargo.toml",
            "web-sys.workspace",
            "ws = { package = \"web-sys\", version = \"1\" }\nweb-sys.workspace",
            "dependencies.ws",
        ),
        (
            "core/Cargo.toml",
            "[lints]",
            "[[test]]\nname = \"x\"\npath = \"x.txt\"\n[lints]",
            "`test`",
        ),
        (
            "rust-toolchain.toml",
            "components",
            "path = \"x\"\ncomponents",
            "`path`",
        ),
        (
            "Cargo.lock",
            "source = \"registry",
            "source = \"git",
            "not from crates.io",
        ),
        ("Cargo.lock", "checksum", "other", "not from crates.io"),
        (
            "Cargo.lock",
            "name = \"openseat-types\"",
            "name = \"more\"",
            "more is not from",
        ),
    ] {
        let mut sources = real();
        let text = sources.get_mut(file).unwrap();
        assert!(text.contains(a), "{file} has no {a}");
        *text = text.replacen(a, b, 1);
        let problems = check_sources(&sources).unwrap_err();
        assert!(
            problems
                .iter()
                .any(|p| p.door == Door::Manifests && p.file == file && p.what.contains(why)),
            "{why}: {problems:?}"
        );
    }
    for file in [
        "Cargo.toml",
        "app/Cargo.toml",
        "core/Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
    ] {
        let mut sources = real();
        sources.remove(file);
        assert!(check_sources(&sources).is_err(), "{file}");
    }
}

#[test]
fn a_file_that_is_not_on_the_list_and_a_link_are_refused() {
    for file in real().keys() {
        assert!(files::allowed(file), "{file}");
    }
    for file in [
        "build.rs",
        "app/build.rs",
        "core/build.rs",
        ".cargo/config.toml",
        "app/.cargo/config.toml",
        "app/src/x.inc",
        "app/src/more.js",
        "app/src/.hidden.rs",
        "app/x.rs",
        "more/Cargo.toml",
        "more/src/lib.rs",
        "app/app/Cargo.toml",
        "static/more.js",
        "static/more/app.css",
        "src/x.js",
        "src/more/x.ts",
        "rustfmt.toml",
        "clippy.toml",
        ".env",
        "app/src/Start.rs",
        "app/rust-toolchain.toml",
        "app/examples/x.rs",
        "app/src/start.js/x.rs.txt",
    ] {
        assert!(!files::allowed(file), "{file}");
    }
    let base = empty("rule-files");
    for dir in ["app/src", "target/debug", "node_modules"] {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    std::fs::write(base.join("target/debug/x.inc"), "").unwrap();
    std::fs::write(base.join("app/src/lib.rs"), "").unwrap();
    assert_eq!(files::read(&base).unwrap().len(), 1);
    let what = |base: &Path| -> Vec<String> {
        let problems = files::read(base).unwrap_err();
        assert!(problems.iter().all(|p| p.door == Door::Files));
        problems.iter().map(ToString::to_string).collect()
    };
    std::fs::write(base.join("build.rs"), "").unwrap();
    assert_eq!(
        what(&base),
        ["dashboard/build.rs: a file that is not on the list"]
    );
    std::fs::remove_file(base.join("build.rs")).unwrap();
    for (from, to) in [("app/src/lib.rs", "app/src/ui.rs"), ("app/src", "core")] {
        symlink(base.join(from), base.join(to)).unwrap();
        assert_eq!(what(&base), [format!("dashboard/{to}: a link")]);
        std::fs::remove_file(base.join(to)).unwrap();
    }
    std::fs::write(base.join("app/src/lib.rs"), [0xff]).unwrap();
    assert_eq!(what(&base).len(), 1);
    std::fs::remove_dir_all(base).unwrap();
}

/// The names in `const NAME = [ … ] as const;` of `dom.ts`.
fn list_of(dom: &str, name: &str) -> BTreeSet<String> {
    let (_, rest) = dom.split_once(&format!("const {name} = [")).unwrap();
    let (list, _) = rest.split_once("] as const").unwrap();
    list.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_tags_and_attributes_are_those_of_dom_ts_and_the_designs_additions() {
    let dom = &real()["src/dom.ts"];
    let words =
        |text: &str| -> BTreeSet<String> { text.split_whitespace().map(str::to_owned).collect() };
    for (ours, classic, more) in [
        (
            TAGS,
            "TAGS",
            "caption dialog fieldset form kbd legend option select small time",
        ),
        (
            ATTRIBUTES,
            "ATTRIBUTES",
            "aria-controls aria-describedby aria-expanded aria-hidden aria-invalid aria-labelledby \
             datetime for inputmode max min name required step",
        ),
        (SVG_TAGS, "SVG_SHAPES", "svg path"),
        (SVG_ATTRIBUTES, "SVG_ATTRIBUTES", "viewBox d focusable"),
    ] {
        let classic = list_of(dom, classic);
        assert!(!classic.is_empty());
        let want: BTreeSet<String> = classic.union(&words(more)).cloned().collect();
        let ours: BTreeSet<String> = ours.iter().map(|n| (*n).to_owned()).collect();
        assert_eq!(ours, want);
    }
}

#[test]
fn what_the_sources_need_is_not_refused() {
    for (file, text) in [
        (
            SCREEN,
            r##"
/// A comment may say Reflect, eval and `innerHTML`.
#[must_use]
#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
pub fn space<'a>(rows: Vec<Row>, name: &'a str) -> impl IntoView {
    use leptos::{ev::SubmitEvent, prelude::*, task::spawn_local};
    use core::fmt::Write as _;
    let ids = Ids { all: vec![JobId::new(text)?], not: !(rows.is_empty()) };
    if !(rows.len() == 1 && matches!(name, "a" | 'b')) { return ().into_any(); }
    let address = "https://docs.example.org/page.html, in HTML";
    let marks = ["\x1b[0m", "\u{2026}", r"\x41", "a\n", "\\"];
    ui! {
        <>
            <a href="#main" class="skip">"To the content"</a>
            <a href={Route::Space.href()} rel="noreferrer">{name}</a>
            <a href={row.address.href()}>"Open"</a>
            <input type="text" data-1p-ignore aria-label="Name" tabindex=0 disabled=off required/>
            <button on:click:capture={move |_| save.run(())} aria-busy={busy.get()}>"Save"</button>
            <Show when={move || open.get()} fallback={|| ()}>
                <p role="status">{format!("{} rows", rows.len())}</p>
            </Show>
            <For each={move || rows.get()} key={|row| row.id.clone()} let:row>
                <bdi>{row.title}</bdi>
            </For>
        </>
    }
}
"##,
        ),
        (
            "app/src/icons.rs",
            "fn i() { ui! { <svg viewBox=\"0 0 24 24\" aria-hidden=\"true\" focusable=\"false\"><path d=\"M4 4h1\"/></svg> } }",
        ),
        (
            "core/src/answers/spaces.rs",
            "#[derive(Clone, Debug, Deserialize)]\n#[serde(rename_all = \"snake_case\", deny_unknown_fields)]\npub struct Space { #[serde(default, rename = \"n\")] name: String }\nfn f<T: DeserializeOwned>() {}",
        ),
        (
            "core/src/route.rs",
            "impl Route { pub fn href(&self) -> String { String::new() } }",
        ),
        (
            "app/src/session.rs",
            "fn f() { window().session_storage(); window().location().assign(x); }",
        ),
        ("app/src/prefs.rs", "fn f() { window().local_storage(); }"),
        (
            "app/src/clock.rs",
            "fn f() { window().set_timeout_with_callback(x); }",
        ),
        (
            "app/src/transport.rs",
            "fn f() { window().fetch_with_request(&Request::new()); }",
        ),
    ] {
        assert_eq!(with(file, text), [], "{file}");
    }
}
