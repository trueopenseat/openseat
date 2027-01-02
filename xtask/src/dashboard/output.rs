//! The check of the built files: what the module may call, what the files hold
//! of the machine that built them, and how much the first screen loads.

use super::build::check_manifest;
use super::glue::{self, glue};
use super::place::FIXED;
use super::tools::Pins;
use super::wasm::sections;
use flate2::{Compression, write::GzEncoder};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

/// The imports that were read and accepted, in `dashboard/`.
pub const ALLOWED: &str = "dashboard/glue-allow.txt";

/// Begins the line of the list with the SHA-256 of all the rest of the glue: the
/// runtime of `wasm-bindgen` and `start.js`.
const REST: &str = "everything beside the imports: ";

/// What the first screen may load, in bytes after gzip 9 (FE-49).
const BUDGET: usize = 900_000;

/// What the first screen loads: of the built files, and of the directory above
/// them, where the styles of the classic dashboard are.
const FIRST_SCREEN: [&str; 4] = ["index.html", "theme-init.js", "app.js", "app.wasm"];
const STYLES: [&str; 2] = ["tokens.css", "app.css"];

/// Exports that `wasm-bindgen` always makes, whether the glue uses them or not.
const OWN_EXPORTS: [&str; 3] = [
    "__abort_handler",
    "__instance_terminated",
    "__wbindgen_free",
];
/// The same, with a hash in the middle of the name.
const OWN_MARKER: (&str, &str) = ("_WASM_SPLIT_MARKER_", "version");

/// Directories that only a machine of somebody has.
const DIRECTORIES: [&str; 5] = [FIXED, "/home/", "/root/", "/Users/", "/tmp/"];
/// The first part of every name of a time zone but the old ones.
const ZONES: [&str; 11] = [
    "Africa/",
    "America/",
    "Antarctica/",
    "Arctic/",
    "Asia/",
    "Atlantic/",
    "Australia/",
    "Etc/",
    "Europe/",
    "Indian/",
    "Pacific/",
];
/// A build of ours falls in one of these.
const YEARS: std::ops::RangeInclusive<u32> = 2026..=2060;

/// Checks the committed files of `dir`.
pub fn check_output(dir: &Path, allow: &str, pins: &Pins) -> Result<(), Vec<String>> {
    let mut problems = check_manifest(dir, pins);
    if let Err(more) = check_built(dir, dir.parent().unwrap_or(dir), allow) {
        problems.extend(more);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Checks files that a build has just made, wherever it was. The styles are in
/// `styles`. Returns how many bytes the first screen loads.
pub fn check_built(dir: &Path, styles: &Path, allow: &str) -> Result<usize, Vec<String>> {
    let mut problems = Vec::new();
    let mut first_screen = Vec::new();
    let files = FIRST_SCREEN.map(|name| (dir, name));
    for (dir, name) in files.into_iter().chain(STYLES.map(|name| (styles, name))) {
        match std::fs::read(dir.join(name)) {
            Ok(bytes) => first_screen.push((name, bytes)),
            Err(e) => problems.push(format!("{name}: {e}")),
        }
    }
    let of = |name: &str| first_screen.iter().find(|(n, _)| *n == name);
    if let (Some((_, text)), Some((_, module))) = (of("app.js"), of("app.wasm")) {
        for (name, bytes) in [("app.js", text), ("app.wasm", module)] {
            problems.extend(traces(bytes).iter().map(|t| format!("{name} holds {t}")));
        }
        match std::str::from_utf8(text) {
            Ok(text) => problems.extend(check_calls(text, module, allow)),
            Err(e) => problems.push(format!("app.js: {e}")),
        }
    }
    match budget(&first_screen) {
        Ok(size) if problems.is_empty() => return Ok(size),
        Ok(_) => {}
        Err(problem) => problems.push(problem),
    }
    Err(problems)
}

/// Compares the glue with the list, and the module with the glue.
pub fn check_calls(text: &str, module: &[u8], allow: &str) -> Vec<String> {
    let glue = match glue(text) {
        Ok(glue) => glue,
        Err(problems) => return problems,
    };
    let mut problems = Vec::new();
    let rest = allow.lines().filter_map(|line| line.strip_prefix(REST));
    if !rest.eq([glue.rest.as_str()]) {
        problems.push(format!(
            "the glue beside its imports is not the one that was read; read the change of \
             app.js, and then write in {ALLOWED}:\n{REST}{}",
            glue.rest
        ));
    }
    let listed: Vec<&str> = allow
        .lines()
        .filter(|line| !line.starts_with(REST))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let allowed: BTreeSet<&str> = listed.iter().copied().collect();
    if allowed.len() != listed.len() {
        problems.push(format!("{ALLOWED} has a line twice"));
    }
    let there: BTreeSet<&str> = glue.imports.iter().map(|i| i.line.as_str()).collect();
    for line in there.difference(&allowed) {
        problems.push(format!(
            "an import is not in {ALLOWED}; read it, and add it with the reason:\n{line}"
        ));
    }
    for line in allowed.difference(&there) {
        problems.push(format!("{ALLOWED} has an import that is not there: {line}"));
    }

    let (imports, exports) = match sections(module) {
        Ok(sections) => sections,
        Err(problem) => {
            problems.push(format!("app.wasm: {problem}"));
            return problems;
        }
    };
    for import in imports.iter().filter(|i| i.module != glue::MODULE) {
        problems.push(format!("app.wasm imports from `{}`", import.module));
    }
    let given: BTreeSet<&str> = glue.imports.iter().map(|i| i.name.as_str()).collect();
    let asked: BTreeSet<&str> = imports.iter().map(|i| i.name.as_str()).collect();
    for name in asked.difference(&given) {
        problems.push(format!(
            "app.wasm imports {name}, which the glue does not give"
        ));
    }
    for name in given.difference(&asked) {
        problems.push(format!(
            "the glue gives {name}, which app.wasm does not import"
        ));
    }
    let exports: BTreeSet<&str> = exports.iter().map(String::as_str).collect();
    let used: BTreeSet<&str> = glue.uses.iter().map(String::as_str).collect();
    for name in exports.difference(&used) {
        let marker = name.starts_with(OWN_MARKER.0) && name.ends_with(OWN_MARKER.1);
        if !OWN_EXPORTS.contains(name) && !marker {
            problems.push(format!(
                "app.wasm exports {name}, which the glue does not use"
            ));
        }
    }
    for name in used.difference(&exports) {
        problems.push(format!(
            "the glue uses {name}, which app.wasm does not export"
        ));
    }
    problems
}

/// What a file holds of the machine and the time of the build.
fn traces(bytes: &[u8]) -> Vec<String> {
    let holds = |text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
    let mut found: Vec<String> = DIRECTORIES
        .into_iter()
        .filter(|dir| holds(dir))
        .map(|dir| format!("a directory of the builder: {dir}"))
        .collect();
    let zones = ZONES.into_iter().filter(|zone| holds(zone));
    found.extend(zones.map(|zone| format!("the name of a time zone: {zone}")));
    // A year alone, not four digits of a hash or of a longer number.
    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let years: BTreeSet<u32> = bytes
        .split(|b| !word(b))
        .filter(|w| w.len() == 4)
        .filter_map(|w| std::str::from_utf8(w).ok()?.parse().ok())
        .filter(|year| YEARS.contains(year))
        .collect();
    found.extend(years.iter().map(|year| format!("a year: {year}")));
    found
}

/// What these files are after gzip, if it is within the budget.
fn budget(files: &[(&str, Vec<u8>)]) -> Result<usize, String> {
    let mut all = 0;
    for (name, bytes) in files {
        all += compressed(bytes).map_err(|e| format!("{name}: {e}"))?;
    }
    if all > BUDGET {
        return Err(format!(
            "the first screen loads {all} bytes after gzip, and {BUDGET} are allowed (FE-49)"
        ));
    }
    Ok(all)
}

fn compressed(bytes: &[u8]) -> std::io::Result<usize> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::best());
    gzip.write_all(bytes)?;
    Ok(gzip.finish()?.len())
}

#[cfg(test)]
mod tests {
    use super::super::{COMMITTED, build::publish, repository, tools};
    use super::*;
    use std::path::PathBuf;

    /// An import as `wasm-bindgen` writes it.
    fn import(name: &str, hash: &str, body: &str) -> String {
        format!(
            "        __wbg_{name}_{hash}: function() {{ return handleError(function (arg0, arg1, arg2) {{\n            {body}\n        }}, arguments); }},\n"
        )
    }

    /// The line of the list for it.
    fn line(name: &str, body: &str) -> String {
        format!(
            "{name}: function() {{ return handleError(function (arg0, arg1, arg2) {{ {body} }}, arguments); }}\n"
        )
    }

    const HASH: &str = "0123456789abcdef";
    const FINE: (&str, &str) = ("remove", "arg0.remove();");

    fn page(imports: &str, rest: &str) -> String {
        format!(
            "export function start() {{\n    wasm.start();\n}}\nfunction __wbg_get_imports() {{\n    const import0 = {{\n        __proto__: null,\n{imports}    }};\n    return {{\n        __proto__: null,\n        \"./app_bg.js\": import0,\n    }};\n}}\n{rest}"
        )
    }

    fn named(names: &[&str], rest: &[u8]) -> Vec<u8> {
        let mut out = vec![u8::try_from(names.len()).unwrap()];
        for name in names {
            if rest.len() == 2 && rest[0] == 0 && rest[1] == 1 {
                out.push(u8::try_from(glue::MODULE.len()).unwrap());
                out.extend(glue::MODULE.as_bytes());
            }
            out.push(u8::try_from(name.len()).unwrap());
            out.extend(name.as_bytes());
            out.extend(rest);
        }
        out
    }

    /// A module with these imports and exports, all functions.
    fn module(imports: &[&str], exports: &[&str]) -> Vec<u8> {
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        for (kind, section) in [(2, named(imports, &[0, 1])), (7, named(exports, &[0, 2]))] {
            wasm.push(kind);
            // Two bytes for the size, as a longer section has.
            let size = section.len();
            wasm.push(u8::try_from(size & 0x7f).unwrap() | 0x80);
            wasm.push(u8::try_from(size >> 7).unwrap());
            wasm.extend(section);
        }
        wasm
    }

    /// A list that fits everything beside the imports of `text`, so that the other
    /// checks are seen alone.
    fn listed(text: &str, lines: &str) -> String {
        let rest = glue::glue(text).map_or_else(|_| String::new(), |glue| glue.rest);
        format!("{REST}{rest}\n{lines}")
    }

    /// The problems of a page with [`FINE`] and one more import, which stands
    /// on the list.
    fn with(name: &str, body: &str) -> Vec<String> {
        let imports = import(FINE.0, HASH, FINE.1) + &import(name, HASH, body);
        let allow = line(FINE.0, FINE.1) + &line(name, body);
        let wasm = module(
            &[
                &format!("__wbg_remove_{HASH}"),
                &format!("__wbg_{name}_{HASH}"),
            ],
            &["start"],
        );
        let text = page(&imports, "");
        check_calls(&text, &wasm, &listed(&text, &allow))
    }

    fn alone(text: &str) -> Vec<String> {
        let wasm = module(&[&format!("__wbg_remove_{HASH}")], &["start"]);
        check_calls(text, &wasm, &listed(text, &line(FINE.0, FINE.1)))
    }

    fn fine() -> String {
        import(FINE.0, HASH, FINE.1)
    }

    fn holds(problems: &[String], text: &str) {
        assert!(
            problems.iter().any(|p| p.contains(text)),
            "{text}: {problems:?}"
        );
    }

    fn real() -> (PathBuf, String, Pins) {
        let repo = repository().unwrap();
        let allow = std::fs::read_to_string(repo.join(ALLOWED)).unwrap();
        let pins = tools::pins(&repo).unwrap();
        (repo, allow, pins)
    }

    #[test]
    fn the_committed_files_pass() {
        let (repo, allow, pins) = real();
        check_output(&repo.join(COMMITTED), &allow, &pins).unwrap();
        // And they were read.
        let text = std::fs::read_to_string(repo.join(COMMITTED).join("app.js")).unwrap();
        let glue = glue(&text).unwrap();
        assert!(glue.imports.len() > 40 && glue.uses.len() > 10, "{glue:?}");
        assert_eq!(glue.exports, ["start"]);
        assert_eq!(glue.classes.len(), 3, "{:?}", glue.classes);
    }

    #[test]
    fn each_refused_import_is_refused_even_when_it_is_on_the_list() {
        for (name, body) in [
            ("set", "const ret = Reflect.set(arg0, arg1, arg2);"),
            ("get", "const ret = Reflect.get(arg0, arg1);"),
            (
                "deleteProperty",
                "const ret = Reflect.deleteProperty(arg0, arg1);",
            ),
            ("get", "const ret = arg0[arg1];"),
            ("get", "const ret = arg0?.[arg1];"),
            ("get", "const ret = getObject(arg0)[arg1];"),
            ("set", "arg0[arg1] = arg2;"),
            ("get", "const ret = arg0[getStringFromWasm0(arg1, arg2)];"),
            (
                "defineProperty",
                "const ret = Object.defineProperty(arg0, arg1, arg2);",
            ),
            (
                "set_innerHTML",
                "arg0.innerHTML = getStringFromWasm0(arg1, arg2);",
            ),
            (
                "set_outerHTML",
                "arg0 . outerHTML += getStringFromWasm0(arg1, arg2);",
            ),
            (
                "insertAdjacentHTML",
                "arg0.insertAdjacentHTML(getStringFromWasm0(arg1, arg2), arg2);",
            ),
            (
                "createContextualFragment",
                "const ret = arg0.createContextualFragment(arg1);",
            ),
            (
                "parseFromString",
                "const ret = arg0.parseFromString(arg1, arg2);",
            ),
            ("write", "arg0.write(getStringFromWasm0(arg1, arg2));"),
            ("writeln", "arg0.writeln(getStringFromWasm0(arg1, arg2));"),
            ("eval", "const ret = eval(getStringFromWasm0(arg0, arg1));"),
            (
                "newnoargs",
                "const ret = new Function(getStringFromWasm0(arg0, arg1));",
            ),
            ("constructor", "const ret = arg0.constructor;"),
            (
                "open",
                "const ret = arg0.open(getStringFromWasm0(arg1, arg2));",
            ),
            ("open", "const ret = open(arg0);"),
            ("postMessage", "arg0.postMessage(arg1);"),
            (
                "new",
                "const ret = new Worker(getStringFromWasm0(arg0, arg1));",
            ),
            (
                "new",
                "const ret = new SharedWorker(getStringFromWasm0(arg0, arg1));",
            ),
            (
                "importScripts",
                "importScripts(getStringFromWasm0(arg0, arg1));",
            ),
            ("setAttributeNS", "arg0.setAttributeNS(arg1, arg2);"),
            ("spelt", "arg0.\\u0069nnerText = arg1;"),
            ("set", "arg0.setHTML(arg1);"),
            ("new", "const ret = new SomeHTMLParser(arg0);"),
            ("click", "arg0.click(); /* a remark */"),
            ("click", "arg0.click(`x`);"),
        ] {
            let problems = with(name, body);
            assert_eq!(problems.len(), 1, "{body}: {problems:?}");
            assert!(
                problems[0].starts_with(&format!("refused: import {name} (")),
                "{body}: {problems:?}"
            );
        }
        // What is like them and stays.
        for (name, body) in [
            ("call", "const ret = arg0.call(arg1, arg2);"),
            (
                "instanceof_HtmlElement",
                "const ret = arg0 instanceof HTMLElement;",
            ),
            ("open", "const ret = arg0.open;"),
            ("new", "const ret = [arg0, arg1];"),
            ("sessionStorage", "const ret = arg0.sessionStorage;"),
        ] {
            assert_eq!(with(name, body), Vec::<String>::new(), "{body}");
        }
    }

    #[test]
    fn what_is_refused_is_refused_beside_the_imports_too() {
        for (rest, why) in [
            ("function f(arg0) { Reflect.set(arg0, 1, 2); }\n", "Reflect"),
            ("function f(x) { x.innerHTML = 1; }\n", "markup"),
            ("function f(arg0) { return arg0[1]; }\n", "`arg0[`"),
            ("function f(x) { return wasm[x]; }\n", "`wasm[`"),
            ("const x = `Function(${val.name})`;\n", "Function"),
            ("const x = window.localStorage;\n", "localStorage"),
            ("const x = window.\\u0065val;\n", "spelling"),
            ("import { x } from './x.js';\n", "another file"),
            ("const x = import('./x.js');\n", "another file"),
            ("    const import1 = {\n", "more than one table"),
        ] {
            holds(&alone(&page(&fine(), rest)), why);
        }
        let known = "function f(val) {\n        return typeof val\n            ? `Function(${val.name})`\n            : 'Function';\n}\n/**\n * May say eval and export.\n */\n";
        assert_eq!(alone(&page(&fine(), known)), Vec::<String>::new());
    }

    #[test]
    fn an_import_with_a_known_name_and_another_body_is_refused() {
        let text = page(&import("remove", HASH, "arg0.click();"), "");
        let problems = alone(&text);
        holds(&problems, "is not in dashboard/glue-allow.txt");
        holds(&problems, "arg0.click();");
        // Another hash is the same import.
        let other = "fedcba9876543210";
        let text = page(&import("remove", other, "arg0.remove();"), "");
        let wasm = module(&[&format!("__wbg_remove_{other}")], &["start"]);
        let allow = listed(&text, &line("remove", "arg0.remove();"));
        assert_eq!(check_calls(&text, &wasm, &allow), Vec::<String>::new());
    }

    #[test]
    fn an_unused_line_of_the_list_is_refused() {
        let wasm = module(&[&format!("__wbg_remove_{HASH}")], &["start"]);
        let lines = line(FINE.0, FINE.1) + "# a remark\n\n" + &line("click", "arg0.click();");
        let allow = listed(&page(&fine(), ""), &lines);
        let problems = check_calls(&page(&fine(), ""), &wasm, &allow);
        assert_eq!(problems.len(), 1, "{problems:?}");
        holds(&problems, "an import that is not there: click");
        let twice = listed(&page(&fine(), ""), &line(FINE.0, FINE.1).repeat(2));
        holds(
            &check_calls(&page(&fine(), ""), &wasm, &twice),
            "a line twice",
        );
    }

    #[test]
    fn the_module_imports_what_the_glue_gives_and_nothing_more() {
        let text = page(&fine(), "");
        let allow = listed(&text, &line(FINE.0, FINE.1));
        let name = format!("__wbg_remove_{HASH}");
        let check = |wasm: &[u8]| check_calls(&text, wasm, &allow);
        assert_eq!(check(&module(&[&name], &["start"])), Vec::<String>::new());
        holds(
            &check(&module(&[&name, "more"], &["start"])),
            "app.wasm imports more",
        );
        holds(
            &check(&module(&[], &["start"])),
            "which app.wasm does not import",
        );
        holds(
            &check(&module(&[&name], &["start", "more"])),
            "app.wasm exports more",
        );
        holds(&check(&module(&[&name], &[])), "the glue uses start");
        // The same name from another module.
        let wasm = module(&[&name], &["start"]);
        let at = wasm.windows(3).position(|w| w == b"app").unwrap();
        let mut elsewhere = wasm.clone();
        elsewhere[at] = b'b';
        holds(&check(&elsewhere), "imports from `./bpp_bg.js`");
        // Not a function; cut short at every byte; no module; a section twice.
        let mut memory = wasm.clone();
        let at = memory
            .windows(HASH.len())
            .position(|w| w == HASH.as_bytes())
            .unwrap();
        memory[at + HASH.len()] = 2;
        holds(&check(&memory), "is not a function");
        for end in 0..wasm.len() {
            assert!(!check(&wasm[..end]).is_empty(), "{end}");
        }
        holds(&check(b"\0asm\x02\0\0\0"), "not a module");
        let mut twice = wasm.clone();
        twice.extend(&wasm[8..]);
        holds(&check(&twice), "a section twice");
    }

    #[test]
    fn the_glue_keeps_only_the_imports_that_the_module_has() {
        let one = import("click", HASH, "arg0.click();");
        let two =
            "        __wbindgen_throw: function(arg0) {\n            throw arg0;\n        },\n"
                .to_owned();
        let keep = |imports: &str, names: &[&str]| {
            glue::keep_imports(&page(imports, ""), &names.iter().copied().collect()).unwrap()
        };
        let all = one.clone() + &fine() + &two;
        let name = format!("__wbg_remove_{HASH}");
        assert_eq!(keep(&all, &[&name]), page(&fine(), ""));
        assert_eq!(keep(&all, &["__wbindgen_throw"]), page(&two, ""));
        let names = [&name, "__wbindgen_throw", &format!("__wbg_click_{HASH}")];
        assert_eq!(keep(&all, &names), page(&all, ""));
        assert!(glue::keep_imports("", &BTreeSet::new()).is_err());
    }

    #[test]
    fn a_change_beside_the_imports_is_refused() {
        let wasm = module(&[&format!("__wbg_remove_{HASH}")], &["start"]);
        let known = "function f() {\n    return __wbg_x_0123456789abcdef;\n}\n";
        let text = page(&fine(), known);
        let allow = listed(&text, &line(FINE.0, FINE.1));
        let check = |rest: &str, allow: &str| check_calls(&page(&fine(), rest), &wasm, allow);
        assert_eq!(check(known, &allow), Vec::<String>::new());
        // Another hash, and other documentation.
        let other = known.replace(HASH, "fedcba9876543210") + "/**\n * New.\n */\n";
        assert_eq!(check(&other, &allow), Vec::<String>::new());
        for rest in [
            known.replace("return", "globalThis.taken = 1; return"),
            known.to_owned() + "// new\n",
            known.to_owned() + "fetch('https://example.org');\n",
        ] {
            holds(&check(&rest, &allow), "is not the one that was read");
        }
        let none = line(FINE.0, FINE.1);
        holds(&check(known, &none), "is not the one that was read");
        let twice = format!("{}\n{allow}", allow.lines().next().unwrap());
        holds(&check(known, &twice), "is not the one that was read");
    }

    #[test]
    fn a_comment_has_one_form() {
        for rest in [
            // What `wasm-bindgen` makes of `/// */ run(); /*`.
            "/**\n * */ globalThis.taken = 1; /*\n */\n",
            "/**\n */ run();\n",
            "/**\n * a\nrun();\n */\n",
            "/** run */\n",
            "/**\n * a\n",
            "run(); /* a */\n",
            "*/\n",
        ] {
            holds(&alone(&page(&fine(), rest)), "the glue has a comment");
        }
        for end in ["\r", "\u{2028}", "\u{2029}"] {
            let rest = format!("// a{end}run();\n");
            holds(&alone(&page(&fine(), &rest)), "an end of a line");
        }
    }

    #[test]
    fn a_second_export_or_a_second_getter_of_storage_is_refused() {
        for (rest, name) in [
            ("export function more() {}\n", "export more"),
            ("export class Sink {}\n", "export class Sink"),
            ("export { initSync, __wbg_init as default };\n", "initSync"),
            ("export default 1;\n", "export default"),
            ("let x; export { x };\n", "export { x }"),
            ("export * from './x.js';\n", "export *"),
            ("export function start() {}\n", "`start` once"),
        ] {
            holds(&alone(&page(&fine(), rest)), name);
        }
        let none = page(&fine(), "").replace("export function", "function");
        holds(&alone(&none), "`start` once");
        for storage in ["localStorage", "sessionStorage"] {
            let body = format!("const ret = arg0.{storage};");
            let two = import(storage, HASH, &body) + &import(storage, "fedcba9876543210", &body);
            holds(&alone(&page(&two, "")), &format!("2 imports of {storage}"));
        }
    }

    #[test]
    fn a_glue_that_cannot_be_read_is_refused() {
        for text in [
            String::new(),
            page("", ""),
            page("        other: (arg0) => arg0,\n", ""),
            page(
                "        get __wbg_x() {\n            return 1;\n        },\n",
                "",
            ),
            page("            arg0.remove();\n", ""),
            page(&fine().replace("        }, arguments); },\n", ""), ""),
            page(&(fine() + &fine()), ""),
            page(&fine(), "").replace("import0,", "other,"),
            page(&fine(), "").replace("get_imports()", "get_imports(memory)"),
        ] {
            holds(&alone(&text), "cannot read the import");
        }
    }

    #[test]
    fn a_changed_byte_an_old_manifest_a_build_from_elsewhere_and_a_zone_name_are_refused() {
        let (repo, allow, pins) = real();
        let base = super::super::tests::empty("output");
        let dir = base.join("rust");
        for name in STYLES {
            let styles = repo.join("crates/openseat-hub/dashboard");
            std::fs::copy(styles.join(name), base.join(name)).unwrap();
        }
        let problems = |file: &str, change: &dyn Fn(Vec<u8>) -> Vec<u8>| {
            publish(&repo.join(COMMITTED), &dir).unwrap();
            let bytes = change(std::fs::read(dir.join(file)).unwrap());
            std::fs::write(dir.join(file), bytes).unwrap();
            check_output(&dir, &allow, &pins).err().unwrap_or_default()
        };
        assert_eq!(problems("app.js", &|b| b), Vec::<String>::new());
        let text = |bytes: Vec<u8>, a: &str, b: &str| {
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.contains(a), "{a}");
            text.replacen(a, b, 1).into_bytes()
        };
        let changed = problems("app.wasm", &|mut b| {
            *b.last_mut().unwrap() ^= 1;
            b
        });
        holds(&changed, "app.wasm is not the file");
        holds(
            &problems("manifest.toml", &|b| text(b, "sha256 = \"", "sha256 = \"0")),
            "is not the file that manifest.toml names",
        );
        holds(
            &problems("manifest.toml", &|b| text(b, "\"one\"", "\"elsewhere\"")),
            "not built in the one place",
        );
        for (found, why) in [
            ("Europe/Copenhagen", "the name of a time zone"),
            ("/home/somebody/", "a directory of the builder"),
            (
                "/var/tmp/openseat-dashboard/src",
                "a directory of the builder",
            ),
            ("on 2027-01-02", "a year: 2027"),
        ] {
            let add = |b: Vec<u8>| text(b, "initSync", &format!("/* {found} */ initSync"));
            holds(&problems("app.js", &add), why);
        }
        std::fs::remove_dir_all(base).unwrap();
        assert!(traces(b"_2027 a2027 20270 2025 etc/").is_empty());
    }

    #[test]
    fn the_budget_counts_compressed_bytes() {
        // Much that says little is small; bytes that look like chance are not.
        let mut state = 1_u64;
        let chance: Vec<u8> = (0..BUDGET / 2)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                state.to_be_bytes()[0]
            })
            .collect();
        let dull = vec![b'a'; 3 * BUDGET];
        let size = budget(&[("a", dull.clone()), ("b", chance.clone())]).unwrap();
        assert!(size > chance.len() && size < BUDGET, "{size}");
        let over = budget(&[("a", chance.clone()), ("b", dull), ("c", chance)]);
        assert!(over.unwrap_err().contains("900000 are allowed"));
    }
}
