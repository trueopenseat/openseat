//! The checks of a plan's names, before one becomes a path, an address or
//! an argument. The Hub's reader of `mix.lock` has the same rules.

use crate::{Code, Failure, FetchPlan, quoted};
use std::collections::BTreeSet;

/// The longest application name, package name and version.
const MAX_NAME: usize = 128;
/// The longest address and path.
const MAX_ARGUMENT: usize = 1024;

/// Refuses a plan with a name that is not a plain one. The first fault is
/// told.
pub fn check(plan: &FetchPlan) -> Result<(), Failure> {
    let refuse = |why: String| Err(Failure::new(Code::UnsupportedSource, why));
    if !is_plain_url(&plan.repository) {
        return refuse("`repositories.hex` is not a plain `https://` address".into());
    }
    let apps = plan
        .hex
        .iter()
        .map(|p| &p.app)
        .chain(plan.git.iter().map(|p| &p.app));
    let mut seen = BTreeSet::new();
    for app in apps {
        if !is_name(app) {
            return refuse(format!(
                "`{}` is not the name of an application",
                quoted(app)
            ));
        }
        if !seen.insert(app) {
            return refuse(format!("`{app}` is named twice"));
        }
    }
    for package in &plan.hex {
        let app = &package.app;
        if !is_name(&package.name) || !is_version(&package.version) {
            return refuse(format!(
                "`{app}` has a package name or a version that is not a plain one"
            ));
        }
        if !is_hex(&package.sha256, &[64]) {
            return refuse(format!("the checksum of `{app}` is not a SHA-256"));
        }
    }
    for package in &plan.git {
        let app = &package.app;
        if !is_plain_url(&package.url) {
            return refuse(format!(
                "`{app}` does not come from a plain `https://` address"
            ));
        }
        if !is_hex(&package.rev, &[40, 64]) {
            return refuse(format!("`{app}` names no full commit"));
        }
        if !package.sparse.as_deref().is_none_or(is_inner_path) {
            return refuse(format!(
                "`{app}` has a `sparse` path that is not a plain path inside its repository"
            ));
        }
    }
    Ok(())
}

fn is_name(text: &str) -> bool {
    text.len() <= MAX_NAME
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_version(text: &str) -> bool {
    (1..=MAX_NAME).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

fn is_hex(text: &str, lengths: &[usize]) -> bool {
    lengths.contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn is_inner_path(path: &str) -> bool {
    (1..=MAX_ARGUMENT).contains(&path.len())
        && !path.starts_with(['/', '-'])
        && !path.contains(|c: char| c == '\\' || c.is_control())
        && path.split('/').all(|part| part != "..")
}

fn is_plain_url(url: &str) -> bool {
    url.len() <= MAX_ARGUMENT && !url.contains(['?', '#']) && https_host(url).is_some()
}

/// The host of an `https://` address, lower-case. None for any other
/// address, and for one with a name or a password in it.
pub fn https_host(url: &str) -> Option<String> {
    if !url
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
    {
        return None;
    }
    let authority = url
        .strip_prefix("https://")?
        .split(['/', '?', '#'])
        .next()?;
    let (host, port) = authority.split_once(':').unwrap_or((authority, "443"));
    let is_host = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    (is_host && port.parse::<u16>().is_ok()).then(|| host.to_ascii_lowercase())
}
