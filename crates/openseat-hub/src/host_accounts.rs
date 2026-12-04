//! What the Hub itself does for a provider of type `pam` (stage 3c, §2):
//! the machine id its recorded issuer names, and the warnings of
//! `openseat-hub check` about the PAM stack of the program's service.

use openseat_auth::provider::ProviderSetup;
use openseat_types::config::ProviderConfig;
use std::fmt::Write as _;
use std::path::Path;

/// Where the machine id is read from, in order.
const MACHINE_ID_FILES: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];
/// The program's configuration, for the name of its PAM service.
pub const PAM_CONFIG: &str = "/etc/openseat/pam.toml";
/// The service the program uses when its configuration names none.
pub const DEFAULT_SERVICE: &str = "openseat";
/// Where PAM's service files are.
pub const PAM_DIR: &str = "/etc/pam.d";

/// The setup of a `pam` provider: no client secret, and the machine id in
/// its configuration. Without a machine id the provider is not used: its
/// accounts would not be tied to this host.
pub fn setup(provider: &ProviderConfig) -> ProviderSetup {
    let mut config = provider.clone();
    let found = MACHINE_ID_FILES
        .iter()
        .find_map(|file| machine_id(Path::new(file)));
    let client_secret = match found {
        Some(id) => {
            config.machine_id = Some(id);
            Ok(String::new())
        }
        None => Err(format!(
            "the machine id cannot be read from {}; host accounts are tied to it",
            MACHINE_ID_FILES[0]
        )),
    };
    ProviderSetup {
        config,
        client_secret,
        metadata: None,
    }
}

/// The machine id in a file: 32 hexadecimal digits on one line.
fn machine_id(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let id = text.trim();
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_ascii_lowercase())
}

/// The PAM service the program uses: `service` in its configuration, or
/// `openseat`.
pub fn service(pam_toml: &str) -> String {
    pam_toml
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "service").then(|| value.trim().trim_matches('"').to_owned())
        })
        .find(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                && !name.starts_with('.')
        })
        .unwrap_or_else(|| DEFAULT_SERVICE.to_owned())
}

/// The lines of a service file that are rules: no comments, no blank
/// lines, the continuation of a line joined.
fn rules(text: &str) -> Vec<String> {
    text.replace("\\\n", " ")
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

/// The files a service file includes: `@include <name>`, and the
/// `include` and `substack` controls.
fn includes(rules: &[String]) -> Vec<String> {
    rules
        .iter()
        .filter_map(|rule| {
            let words: Vec<&str> = rule.split_whitespace().collect();
            match words.as_slice() {
                ["@include", name, ..] => Some((*name).to_owned()),
                [_, "include" | "substack", name, ..] => Some((*name).to_owned()),
                _ => None,
            }
        })
        .filter(|name| !name.contains('/') && !name.starts_with('.'))
        .collect()
}

/// The module a word of a rule names, without its directory and `.so`.
fn module_name(word: &str) -> &str {
    word.rsplit('/')
        .next()
        .unwrap_or(word)
        .trim_end_matches(".so")
}

/// What `openseat-hub check` says about the PAM stack of `service`, read
/// from `pam_dir` with the files it includes, one level deep. The first
/// warning is always given.
pub fn stack_warnings(pam_dir: &Path, service: &str) -> Vec<String> {
    let mut warnings = vec![
        "the service asks for the password only: where SSH or the console require a second \
         factor, the Hub does not. A site that needs one uses SAML or OIDC instead"
            .to_owned(),
    ];
    let file = pam_dir.join(service);
    let Ok(text) = std::fs::read_to_string(&file) else {
        warnings.push(format!(
            "the PAM service file {} cannot be read; openseat-pam refuses every password \
             without it",
            file.display()
        ));
        return warnings;
    };
    let mut all = rules(&text);
    for name in includes(&all.clone()) {
        if let Ok(text) = std::fs::read_to_string(pam_dir.join(&name)) {
            all.extend(rules(&text));
        }
    }
    let has = |module: &str| {
        all.iter()
            .any(|rule| rule.split_whitespace().any(|w| module_name(w) == module))
    };
    if all
        .iter()
        .any(|rule| rule.split_whitespace().nth(1) == Some("sufficient"))
    {
        warnings.push(
            "the stack has a `sufficient` line: such a module can let a person in without \
             the password"
                .to_owned(),
        );
    }
    if all.iter().any(|rule| {
        let words: Vec<&str> = rule.split_whitespace().collect();
        words.iter().any(|w| {
            let module = module_name(w);
            module == "pam_google_authenticator" || module == "pam_oath"
        }) && words.contains(&"nullok")
    }) {
        warnings.push(
            "the stack has a one-time-code module with `nullok`: it can let a person in without \
             the code"
                .to_owned(),
        );
    }
    if has("pam_access") || has("pam_rhosts") || has("pam_rhosts_auth") {
        warnings.push(
            "the stack has a rule on the remote host (`pam_access` or `pam_rhosts`): the \
             address it sees is the one the Hub reports, and a Hub that has been taken over can \
             claim any address. Do not rely on such rules for this service"
                .to_owned(),
        );
    }
    if has("pam_faillock") || has("pam_tally2") {
        warnings.push(
            "the stack has `pam_faillock`: failed sign-ins through the Hub count there and can \
             lock the account for every service with the module, SSH included"
                .to_owned(),
        );
    }
    warnings
}

/// The lines `openseat-hub check` prints for a `pam` provider.
pub fn check_lines(provider: &ProviderConfig) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "    the program's socket: {}; the operator enables it with `systemctl enable --now \
         openseat-pam.socket`",
        provider.pam_socket().display()
    );
    let service = std::fs::read_to_string(PAM_CONFIG)
        .map(|text| service(&text))
        .unwrap_or_else(|_| DEFAULT_SERVICE.to_owned());
    for warning in stack_warnings(Path::new(PAM_DIR), &service) {
        let _ = writeln!(out, "    warning: {warning}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_name_comes_from_the_program_configuration() {
        assert_eq!(service(""), "openseat");
        assert_eq!(service("service = \"hub-auth\"\n"), "hub-auth");
        assert_eq!(service("service = \"../shadow\"\n"), "openseat");
        assert_eq!(
            service("# service = \"x\"\nallowed_groups = []\n"),
            "openseat"
        );
    }

    #[test]
    fn the_stack_warnings_follow_the_service_file_and_its_includes() {
        let dir = tempfile::tempdir().unwrap();
        let shipped =
            "# shipped\nauth     required   pam_unix.so\naccount  required   pam_unix.so\n";
        std::fs::write(dir.path().join("openseat"), shipped).unwrap();
        let warnings = stack_warnings(dir.path(), "openseat");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("second factor"));

        std::fs::write(
            dir.path().join("common-auth"),
            "auth [success=1 default=ignore] pam_unix.so nullok\n\
             auth sufficient pam_sss.so\nauth required pam_faillock.so preauth\n\
             auth required pam_google_authenticator.so nullok\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("openseat"),
            "@include common-auth\naccount required pam_access.so\n",
        )
        .unwrap();
        let text = stack_warnings(dir.path(), "openseat").join("\n");
        for expected in ["sufficient", "one-time-code", "pam_access", "pam_faillock"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }

        let text = stack_warnings(dir.path(), "absent").join("\n");
        assert!(text.contains("cannot be read"));
    }

    #[test]
    fn a_machine_id_is_thirty_two_hexadecimal_digits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("machine-id");
        std::fs::write(&file, "0123456789ABCDEF0123456789abcdef\n").unwrap();
        assert_eq!(
            machine_id(&file).as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        std::fs::write(&file, "uninitialized\n").unwrap();
        assert_eq!(machine_id(&file), None);
    }
}
