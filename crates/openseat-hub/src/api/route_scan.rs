//! The names of the routes the router mounts, read from its source: for the
//! tests that every route has a row (the dashboard's table, the oracle).

use std::collections::BTreeSet;

/// The names of the routes `router` mounts, as its source writes them:
/// `&t_runs::CREATE` in a `.mount(` and `t_types::DETECT.path` in a
/// `.route(`.
pub(super) fn mounted() -> BTreeSet<String> {
    let source = include_str!("mod.rs");
    let start = source.find("pub fn router(").expect("the router");
    let end = source[start..].find("let hub = ").expect("its end") + start;
    let body = &source[start..end];
    let mut names = BTreeSet::new();
    for (at, _) in body
        .match_indices("&t_")
        .chain(body.match_indices("&types::"))
    {
        names.insert(path_at(&body[at + 1..]));
    }
    for (at, _) in body.match_indices(".path") {
        let before = &body[..at];
        let from = before
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
            .map_or(0, |i| i + 1);
        names.insert(before[from..].to_owned());
    }
    names
}

pub(super) fn path_at(text: &str) -> String {
    text.chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
        .collect()
}

pub(super) fn normal(name: &str) -> String {
    name.chars().filter(|c| !c.is_whitespace()).collect()
}
