//! The site's address: `SITE_BASE_URL` made into the root and one version's
//! base, in the one form every step of the build uses.

/// The root of the site: `https://` only, no query, fragment, quote, space
/// or backslash, and exactly one `/` at the end.
pub fn site_root(raw: &str) -> Result<String, String> {
    let unset = "SITE_BASE_URL is not set. Set the repository variable SITE_BASE_URL to the site's address.";
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(unset.to_owned());
    }
    let rest = raw
        .strip_prefix("https://")
        .ok_or_else(|| "SITE_BASE_URL must start with https://".to_owned())?;
    if let Some(c) = rest
        .chars()
        .find(|c| c.is_whitespace() || c.is_control() || "?#\"'`\\<>".contains(*c))
    {
        return Err(format!(
            "SITE_BASE_URL must be a plain address: it holds {c:?}"
        ));
    }
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() || rest.starts_with('/') {
        return Err("SITE_BASE_URL has no host".to_owned());
    }
    if rest.contains("//") {
        return Err("SITE_BASE_URL has an empty path segment".to_owned());
    }
    Ok(format!("https://{rest}/"))
}

/// The base of one version: `<root><version>/`.
pub fn version_base(root: &str, version: &str) -> String {
    format!("{root}{version}/")
}

/// `value` as a regular expression that matches it at the start of a
/// string and nothing else: anchored, every metacharacter escaped.
pub fn anchored_regex(value: &str) -> String {
    let mut out = String::from("^");
    for c in value.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The four lines of `cargo xtask site-urls <version>`.
pub fn lines(raw: &str, version: &str) -> Result<String, String> {
    if version.is_empty()
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(format!("{version:?} is not a version name"));
    }
    let root = site_root(raw)?;
    let base = version_base(&root, version);
    Ok(format!(
        "ROOT='{root}'\nBASE='{base}'\nROOT_RE='{}'\nBASE_RE='{}'\n",
        anchored_regex(&root),
        anchored_regex(&base)
    ))
}
