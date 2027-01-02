//! Takes the exports out of the glue that `wasm-bindgen` wrote, but for the
//! start of the dashboard. The served file holds the glue and `start.js`, so
//! nothing needs to import from it, and nothing else may be given away.

use super::glue::without_docs;

/// Classes of `wasm-streams`, which Leptos links and nothing here uses.
const CLASSES: [&str; 3] = [
    "IntoUnderlyingByteSource",
    "IntoUnderlyingSink",
    "IntoUnderlyingSource",
];

/// The loader, as the last line of the glue gives it away.
const LOADER: &str = "export { initSync, __wbg_init as default };";

/// The one export that stays.
const START: &str = "export function start() {";

/// The glue without them. An error when it is not the text we expect: another
/// release of a tool or another crate has changed it, and a person has to look.
pub fn take_exports(glue: &str) -> Result<String, String> {
    let once = |line: &str| match glue.lines().filter(|l| *l == line).count() {
        1 => Ok(()),
        n => Err(format!(
            "the glue has the line `{line}` {n} times, not once"
        )),
    };
    let lines: Vec<&str> = glue.lines().collect();
    let code = without_docs(&lines)?;
    let classes = CLASSES.map(|name| format!("export class {name} {{"));
    for line in classes.iter().map(String::as_str).chain([LOADER, START]) {
        once(line)?;
    }
    if glue.trim_end().lines().last() != Some(LOADER) {
        return Err(format!("the last line of the glue is not `{LOADER}`"));
    }
    for line in &code {
        let known = *line == LOADER || *line == START || classes.iter().any(|class| class == line);
        if !known && names_export(line) {
            return Err(format!(
                "the glue has an export that is not expected: `{line}`"
            ));
        }
    }
    let mut out = String::with_capacity(glue.len());
    for line in glue.lines() {
        if line == LOADER {
            continue;
        }
        if classes.iter().any(|class| class == line) {
            out.push_str(line.trim_start_matches("export "));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    Ok(out)
}

/// Whether a line of code has the word `export`.
fn names_export(line: &str) -> bool {
    line.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .any(|word| word == "export")
}
