//! The pinned tools of the site build, from `site/tools.toml`.

/// One line per tool: `name<TAB>version<TAB>url<TAB>sha256<TAB>member`.
pub fn lines(text: &str) -> Result<String, Vec<String>> {
    let table: toml::Table = text
        .parse()
        .map_err(|e| vec![format!("site/tools.toml: {e}")])?;
    let mut out = String::new();
    let mut problems = Vec::new();
    for (name, tool) in &table {
        let Some(tool) = tool.as_table() else {
            problems.push(format!("{name} is not a table"));
            continue;
        };
        let mut get = |key: &str| match tool.get(key).and_then(toml::Value::as_str) {
            Some(v) if !v.is_empty() && !v.contains(['\t', '\n']) => v.to_owned(),
            _ => {
                problems.push(format!("{name}: `{key}` is missing or not plain text"));
                String::new()
            }
        };
        let (version, url, sha, member) =
            (get("version"), get("url"), get("sha256"), get("member"));
        if !url.is_empty() && !url.starts_with("https://") {
            problems.push(format!("{name}: `url` must be https://"));
        }
        if !sha.is_empty() && !(sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit())) {
            problems.push(format!("{name}: `sha256` is not 64 hex digits"));
        }
        out.push_str(&format!("{name}\t{version}\t{url}\t{sha}\t{member}\n"));
    }
    if problems.is_empty() {
        Ok(out)
    } else {
        Err(problems)
    }
}
