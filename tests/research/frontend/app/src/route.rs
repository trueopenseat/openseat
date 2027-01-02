//! The addresses of the dashboard (FE-2): one variant for each kind of screen,
//! read from and written to the fragment of the page's address.

/// A screen. `admin` and `galaxies` hold the parts that follow them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Spaces,
    Space {
        name: String,
        tab: String,
        id: Option<String>,
    },
    Galaxies(Vec<String>),
    Tokens,
    Admin(Vec<String>),
    /// A page of the probe that shows one component.
    #[cfg(feature = "components")]
    Component(String),
    NotFound,
}

/// The part of a space that an address without one means.
const FIRST_TAB: &str = "status";

impl Route {
    /// Reads a fragment, with or without its `#/`.
    pub fn parse(hash: &str) -> Route {
        let path = hash.strip_prefix('#').unwrap_or(hash);
        let path = path.strip_prefix('/').unwrap_or(path);
        if path.is_empty() {
            return Route::Spaces;
        }
        let Some(parts) = path.split('/').map(decode).collect::<Option<Vec<_>>>() else {
            return Route::NotFound;
        };
        let mut parts = parts.into_iter();
        let first = parts.next().unwrap_or_default();
        match first.as_str() {
            "" => Route::Spaces,
            "spaces" => match parts.next() {
                None => Route::Spaces,
                Some(name) => Route::Space {
                    name,
                    tab: parts.next().unwrap_or_else(|| FIRST_TAB.to_owned()),
                    id: parts.next(),
                },
            },
            "galaxies" => Route::Galaxies(parts.collect()),
            "tokens" => Route::Tokens,
            "admin" => Route::Admin(parts.collect()),
            #[cfg(feature = "components")]
            "c" => Route::Component(parts.next().unwrap_or_default()),
            _ => Route::NotFound,
        }
    }

    /// The address, as a link of the page gives it.
    pub fn href(&self) -> String {
        match self {
            Route::Spaces | Route::NotFound => "#/".to_owned(),
            Route::Space { name, tab, id } => {
                let mut parts = vec!["spaces", name];
                if tab != FIRST_TAB || id.is_some() {
                    parts.push(tab);
                }
                parts.extend(id.as_deref());
                join(&parts)
            }
            Route::Galaxies(rest) => join_under("galaxies", rest),
            Route::Tokens => "#/tokens".to_owned(),
            Route::Admin(rest) => join_under("admin", rest),
            #[cfg(feature = "components")]
            Route::Component(name) => join(&["c", name]),
        }
    }
}

fn join_under(first: &str, rest: &[String]) -> String {
    let mut parts = vec![first];
    parts.extend(rest.iter().map(String::as_str));
    join(&parts)
}

fn join(parts: &[&str]) -> String {
    let mut out = String::from("#");
    for part in parts {
        out.push('/');
        encode_into(part, &mut out);
    }
    out
}

/// What `encodeURIComponent` gives.
pub fn encode(text: &str) -> String {
    let mut out = String::new();
    encode_into(text, &mut out);
    out
}

fn encode_into(text: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 15)]));
        }
    }
}

/// What `decodeURIComponent` gives; `None` where that throws.
fn decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            let value = digit()? * 16 + digit()?;
            out.push(u8::try_from(value).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(name: &str, tab: &str, id: Option<&str>) -> Route {
        Route::Space {
            name: name.to_owned(),
            tab: tab.to_owned(),
            id: id.map(str::to_owned),
        }
    }

    #[test]
    fn every_address_of_today_is_parsed_and_written_back() {
        let parts = |p: &[&str]| p.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut today = vec![
            ("#/".to_owned(), Route::Spaces),
            ("#/spaces/sales".to_owned(), space("sales", "status", None)),
            (
                "#/spaces/a%20%2F%C5%BC".to_owned(),
                space("a /ż", "status", None),
            ),
            (
                "#/spaces/sales/logs/k3v7abcd2345".to_owned(),
                space("sales", "logs", Some("k3v7abcd2345")),
            ),
            ("#/tokens".to_owned(), Route::Tokens),
            ("#/galaxies".to_owned(), Route::Galaxies(vec![])),
            (
                "#/galaxies/lab/members".to_owned(),
                Route::Galaxies(parts(&["lab", "members"])),
            ),
            ("#/admin".to_owned(), Route::Admin(vec![])),
            (
                "#/admin/roles/space/viewer".to_owned(),
                Route::Admin(parts(&["roles", "space", "viewer"])),
            ),
        ];
        // The parts of a space but the first, which has the short address.
        for tab in [
            "versions",
            "deployments",
            "logs",
            "runs",
            "schedule",
            "variants",
            "source",
            "settings",
            "parameters",
            "secrets",
            "access",
            "addresses",
            "integrations",
            "mail",
            "notifications",
        ] {
            today.push((format!("#/spaces/sales/{tab}"), space("sales", tab, None)));
        }
        for part in [
            "users",
            "groups",
            "roles",
            "integrations",
            "backends",
            "nodes",
            "images",
            "types",
            "events",
            "status",
        ] {
            today.push((format!("#/admin/{part}"), Route::Admin(parts(&[part]))));
        }
        for (address, route) in today {
            assert_eq!(Route::parse(&address), route, "{address}");
            assert_eq!(route.href(), address);
        }
        // Other ways to write two of them.
        for address in ["", "#", "#/spaces"] {
            assert_eq!(Route::parse(address), Route::Spaces, "{address}");
        }
        assert_eq!(
            Route::parse("#/spaces/sales/status"),
            space("sales", "status", None)
        );
    }

    #[test]
    fn what_is_no_address_is_not_found() {
        for address in ["#/spaces/%E0", "#/spaces/%", "#/spaces/%4", "#/nowhere"] {
            assert_eq!(Route::parse(address), Route::NotFound, "{address}");
        }
    }
}
