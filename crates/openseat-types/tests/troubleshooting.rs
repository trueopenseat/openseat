//! The specification requires an entry in `docs/troubleshooting.md` for
//! every error code. This test fails when a code is added without one.

use openseat_types::ErrorCode;
use std::path::Path;

fn guide() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/troubleshooting.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The codes that have a heading of their own: a line that begins with
/// `#` and holds the code in backquotes.
fn headings(guide: &str) -> Vec<&str> {
    guide
        .lines()
        .filter(|line| line.starts_with('#'))
        .filter_map(|line| {
            let (_, rest) = line.split_once('`')?;
            let (code, _) = rest.split_once('`')?;
            Some(code)
        })
        .collect()
}

#[test]
fn every_error_code_has_an_entry_in_the_troubleshooting_guide() {
    let guide = guide();
    let headings = headings(&guide);
    let missing: Vec<&str> = ErrorCode::ALL
        .iter()
        .map(|code| code.as_str())
        .filter(|code| !headings.contains(code))
        .collect();
    assert!(
        missing.is_empty(),
        "docs/troubleshooting.md has no heading for: {}. Add a section `### `<code>`` that says \
         what the code means, who must act and what to do.",
        missing.join(", ")
    );
}

#[test]
fn the_guide_has_no_entry_for_a_code_that_does_not_exist() {
    let guide = guide();
    let unknown: Vec<&str> = headings(&guide)
        .into_iter()
        .filter(|heading| heading.parse::<ErrorCode>().is_err())
        .collect();
    assert!(
        unknown.is_empty(),
        "docs/troubleshooting.md has a heading for a code that is not an error code: {}",
        unknown.join(", ")
    );
}

#[test]
fn every_entry_states_the_fault_of_its_code() {
    let guide = guide();
    for code in ErrorCode::ALL {
        let heading = format!("### `{code}`");
        let start = guide
            .find(&heading)
            .unwrap_or_else(|| panic!("no entry for {code}"));
        let entry = &guide[start + heading.len()..];
        let entry = entry.split("\n#").next().unwrap_or(entry);
        let fault = serde_json::to_value(code.fault()).unwrap();
        let fault = format!("Fault: {}.", fault.as_str().unwrap());
        assert!(
            entry.contains(&fault),
            "the entry of {code} must say `{fault}`"
        );
        let status = match code.http_status() {
            Some(status) => format!("HTTP {status}."),
            None => "HTTP none.".to_owned(),
        };
        assert!(
            entry.contains(&status),
            "the entry of {code} must say `{status}`"
        );
    }
}
