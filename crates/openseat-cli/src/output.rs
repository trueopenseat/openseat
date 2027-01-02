//! What the CLI prints, and the exit code it ends with.
//!
//! Results go to standard output: tables for a person, or with `--json` the
//! API's own types as JSON. Progress and errors go to standard error.

use openseat_types::api::ErrorBody;
use openseat_types::error::{Error, ErrorCode, Fault};
use serde::Serialize;
use std::io::Write;

/// The exit codes of core §15.
pub const EXIT_FAILED: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_NOT_ALLOWED: u8 = 3;
pub const EXIT_UNREACHABLE: u8 = 4;

/// Why a command did not succeed.
#[derive(Debug)]
pub enum Failure {
    /// The operation failed with one of the stable codes: on the server, or
    /// in a check the CLI makes with the same rules before it sends.
    Api(Box<ErrorBody>),
    /// The server answered with an error that has a word this release does
    /// not know. It is shown as the server wrote it.
    Unknown(Box<UnknownError>),
    /// The command was used wrongly, or the project directory is not ready.
    Usage(String),
    /// No token is stored for this server.
    NotSignedIn(String),
    /// The server did not answer, or speaks another API version.
    Unreachable(String),
    /// A run that the command followed or waited for did not succeed.
    /// The command ends with the run's own exit code.
    RunEnded { code: u8, message: String },
    /// Another failure, with what to do next where the command knows it
    /// better than the code tells.
    Advised { failure: Box<Failure>, next: String },
}

/// An error with a word of a later release: its code, its phase or whose
/// fault it is.
#[derive(Debug)]
pub struct UnknownError {
    pub code: String,
    pub message: String,
    /// The whole of it, an object.
    pub body: serde_json::Value,
}

impl UnknownError {
    pub fn of(body: serde_json::Value) -> Self {
        let text = |name: &str, none: &str| {
            let text = body.get(name).and_then(|v| v.as_str());
            text.unwrap_or(none).to_owned()
        };
        Self {
            code: text("code", "unknown"),
            message: text("message", "the server gave no reason"),
            body,
        }
    }
}

pub type Result<T> = std::result::Result<T, Failure>;

impl Failure {
    pub fn usage(message: impl Into<String>) -> Self {
        Failure::Usage(message.into())
    }

    /// The same failure with its own next step.
    pub fn advised(self, next: String) -> Self {
        Failure::Advised {
            failure: Box::new(self),
            next,
        }
    }

    pub fn unreachable(message: impl Into<String>) -> Self {
        Failure::Unreachable(message.into())
    }

    pub fn exit_code(&self) -> u8 {
        match self {
            Failure::Api(body) if body.code.as_str().starts_with("auth.") => EXIT_NOT_ALLOWED,
            Failure::Api(_) => EXIT_FAILED,
            Failure::Unknown(e) if e.code.starts_with("auth.") => EXIT_NOT_ALLOWED,
            Failure::Unknown(_) => EXIT_FAILED,
            Failure::Usage(_) => EXIT_USAGE,
            Failure::NotSignedIn(_) => EXIT_NOT_ALLOWED,
            Failure::Unreachable(_) => EXIT_UNREACHABLE,
            Failure::RunEnded { code, .. } => *code,
            Failure::Advised { failure, .. } => failure.exit_code(),
        }
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Api(Box::new(e.into()))
    }
}

impl From<ErrorBody> for Failure {
    fn from(e: ErrorBody) -> Self {
        Failure::Api(Box::new(e))
    }
}

/// Who has to act, in words.
pub fn fault_text(fault: Fault) -> &'static str {
    match fault {
        Fault::Caller => "caller (the request needs a change)",
        Fault::Bundle => "bundle (the project or its lockfile needs a change)",
        Fault::Operator => "operator (the server's configuration or host; ask its administrator)",
        Fault::Hub => "hub (a fault of the server itself; report it with the request id)",
    }
}

/// What to do next for the codes where one sentence helps.
pub fn suggestion(code: ErrorCode) -> Option<&'static str> {
    Some(match code {
        ErrorCode::AuthInvalidCredentials | ErrorCode::AuthTokenExpired => {
            "Sign in again with `openseat login`."
        }
        ErrorCode::AuthThrottled => "Wait before trying again; each failed attempt adds delay.",
        ErrorCode::AuthForbidden => {
            "Ask the owner of the space or the galaxy, or an administrator, for the role this needs, or use a token whose scope covers it."
        }
        ErrorCode::ConflictRevision => "Someone else changed it meanwhile; run the command again.",
        ErrorCode::UserSelfLockout => {
            "Ask another administrator to make this change; you cannot disable, demote or delete your own account."
        }
        ErrorCode::ConflictNameTaken => {
            "Choose another name; a space's is `[space] name` in openseat.toml."
        }
        ErrorCode::GalaxyNotFound => "See the galaxies you may open with `openseat galaxy list`.",
        ErrorCode::GalaxyLastOwner => {
            "Make another account an owner first, with `openseat galaxy members add` or `role`."
        }
        ErrorCode::VolumeNotFound => "See the galaxy's volumes with `openseat galaxy volume list`.",
        ErrorCode::VolumeInUse => {
            "Take it from each space first, with `openseat galaxy volume unmount`."
        }
        ErrorCode::VolumeWriterTaken => {
            "Mount it with `--read-only`; or let several spaces write, if their programs can, with `openseat galaxy volume resize ... --shared-writers on`."
        }
        ErrorCode::VolumeOverQuota => {
            "Delete files in it, or raise its quota with `openseat galaxy volume resize`."
        }
        ErrorCode::DeployInProgress => {
            "Run `openseat deploy --wait` to queue behind the deployment in progress."
        }
        ErrorCode::DeployTypeMismatch => {
            "A space keeps its type; deploy to a space with another name."
        }
        ErrorCode::PlanUnknownType => "See the installed types with `openseat content-types list`.",
        ErrorCode::PlanInvalidProjectFile => "Correct openseat.toml and deploy again.",
        ErrorCode::PlanScriptError => {
            "The content type's definition is at fault, not your project: give this message to the server's operator."
        }
        ErrorCode::PlanLockfileMissing => {
            "Add a lockfile: `uv lock` for Python, `renv::snapshot()` for R, `cargo generate-lockfile` for Rust, `mix deps.get` for Elixir."
        }
        ErrorCode::PlanMissingPackage => "Add the package to the project and lock again.",
        ErrorCode::RestorePackageBuildFailed => {
            "Read the build log above; a missing system library has to be installed by the operator."
        }
        ErrorCode::RestoreInterpreterUnavailable => {
            "Ask for one of the installed versions in `[runtime]`, or ask the operator to install this one."
        }
        ErrorCode::InstanceReadinessTimeout | ErrorCode::InstanceExitedAtStart => {
            "Read the instance's output above; `openseat logs` shows more."
        }
        ErrorCode::InstanceOomKilled => "Raise `resources.memory` with `openseat settings set`.",
        ErrorCode::SpaceNotDeployed => "Deploy it first with `openseat deploy`.",
        ErrorCode::RunAlreadyActive => {
            "Wait for the run, or cancel it with `openseat runs cancel`; `[job] concurrency` decides what a second request does."
        }
        ErrorCode::RunQueueFull => "Try again when a waiting run has started.",
        ErrorCode::RunFailed => "Read the run's output: `openseat runs log <id>`.",
        ErrorCode::RunTimedOut => "Raise `[job] run_timeout` if the run needs longer.",
        ErrorCode::RunOomKilled => "Raise `resources.memory` with `openseat settings set`.",
        ErrorCode::RunOutputRefused => {
            "An output may hold only regular files and directories: no links, pipes or set-user-id files."
        }
        ErrorCode::RunOutputTooLarge => {
            "Write less output, or ask the operator to raise `limits.output_size` or `limits.output_files`."
        }
        ErrorCode::RunLost => "Start the run again with `openseat run`.",
        ErrorCode::ParamsOwnerOnly => {
            "Start the run without `--param`, or ask the space's owner to start it."
        }
        ErrorCode::ParamsUseVariant => {
            "A document takes other values through a variant in its project file."
        }
        _ => return None,
    })
}

/// How results are printed.
#[derive(Clone, Copy, Debug)]
pub struct Output {
    pub json: bool,
}

impl Output {
    /// Prints a result: as JSON with `--json`, otherwise by `human`.
    pub fn emit<T: Serialize>(&self, value: &T, human: impl FnOnce()) {
        if self.json {
            print_json(value);
        } else {
            human();
        }
    }

    /// A line of progress. With `--json`, standard output is kept for the
    /// result, so progress goes to standard error.
    pub fn progress(&self, line: &str) {
        if self.json {
            eprintln!("{line}");
        } else {
            println!("{line}");
            // A following command may be reading a pipe.
            let _ = std::io::stdout().flush();
        }
    }

    /// Reports a failure on standard error.
    pub fn failure(&self, failure: &Failure) {
        if self.json {
            if let Some(value) = failure_json(failure) {
                eprintln!("{value}");
            }
            return;
        }
        match failure {
            Failure::Advised { failure, next } => match &**failure {
                Failure::Api(body) => eprint!("{}", render_with(body, Some(next))),
                other => {
                    self.failure(other);
                    eprintln!("  next:  {next}");
                }
            },
            Failure::Api(body) => eprint!("{}", render_error(body)),
            Failure::Unknown(error) => eprint!("{}", render_unknown(error)),
            Failure::Usage(m) | Failure::NotSignedIn(m) | Failure::Unreachable(m) => {
                eprintln!("error: {m}");
            }
            Failure::RunEnded { message, .. } => eprintln!("{message}"),
        }
    }
}

/// A failure as `--json` prints it.
fn failure_json(failure: &Failure) -> Option<serde_json::Value> {
    Some(match failure {
        Failure::Api(body) => serde_json::json!({ "error": body }),
        Failure::Unknown(error) => serde_json::json!({ "error": error.body }),
        Failure::Usage(m) | Failure::NotSignedIn(m) | Failure::Unreachable(m) => {
            serde_json::json!({ "error": { "message": m } })
        }
        // The run's record was printed as the result.
        Failure::RunEnded { .. } => return None,
        Failure::Advised { failure, next } => {
            let mut value = failure_json(failure)?;
            value["error"]["next"] = next.as_str().into();
            value
        }
    })
}

pub fn print_json<T: Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => println!("{text}"),
        Err(e) => eprintln!("error: the result could not be written as JSON: {e}"),
    }
}

/// The most lines an error's message is shown in. The last one holds all that
/// comes after the others, at most [`MESSAGE_REST`] characters of it.
const MESSAGE_LINES: usize = 20;
const MESSAGE_REST: usize = 500;

/// An error as a person reads it: the code first, then who has to act.
pub fn render_error(body: &ErrorBody) -> String {
    render_with(body, suggestion(body.code))
}

fn render_with(body: &ErrorBody, next: Option<&str>) -> String {
    render(&Shown {
        code: body.code.as_str(),
        message: &body.message,
        phase: body.phase.map(|p| p.as_str()),
        fault: Some(fault_text(body.fault)),
        next,
        log_tail: body.log_tail.iter().map(String::as_str).collect(),
        request_id: body.request_id.as_deref(),
    })
}

/// An error with a word of a later release, by the words the Hub sent.
fn render_unknown(error: &UnknownError) -> String {
    let text = |name: &str| error.body.get(name).and_then(|v| v.as_str());
    let tail = error.body.get("log_tail").and_then(|v| v.as_array());
    render(&Shown {
        code: &error.code,
        message: &error.message,
        phase: text("phase"),
        fault: text("fault"),
        next: None,
        log_tail: tail
            .into_iter()
            .flatten()
            .filter_map(|l| l.as_str())
            .collect(),
        request_id: text("request_id"),
    })
}

/// What is shown of an error.
struct Shown<'a> {
    code: &'a str,
    message: &'a str,
    phase: Option<&'a str>,
    fault: Option<&'a str>,
    next: Option<&'a str>,
    log_tail: Vec<&'a str>,
    request_id: Option<&'a str>,
}

fn render(error: &Shown<'_>) -> String {
    // The first lines of a message stay lines, such as code to copy; what a
    // very long one has after them is one line, and cut. They are set in
    // deeper than the lines below, so that none passes for one of these.
    let mut message = error.message.trim_end().splitn(MESSAGE_LINES, '\n');
    let first = clean(message.next().unwrap_or_default());
    let mut out = format!("error: {}: {first}\n", clean(error.code));
    for (n, line) in message.enumerate() {
        let rest = n + 2 == MESSAGE_LINES;
        let cut = line.char_indices().nth(MESSAGE_REST).filter(|_| rest);
        let line = match cut {
            Some((at, _)) => format!("{} ... (`--json` shows all of it)", clean(&line[..at])),
            None => clean(line),
        };
        let line = format!("    {line}");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    if let Some(phase) = error.phase {
        out.push_str(&format!("  phase: {}\n", clean(phase)));
    }
    out.push_str(&format!("  code:  {}\n", clean(error.code)));
    if let Some(fault) = error.fault {
        out.push_str(&format!("  fault: {}\n", clean(fault)));
    }
    if let Some(next) = error.next {
        out.push_str(&format!("  next:  {next}\n"));
    }
    if !error.log_tail.is_empty() {
        out.push_str("  log:\n");
        for line in &error.log_tail {
            out.push_str(&format!("    | {}\n", clean(line)));
        }
    }
    if let Some(id) = error.request_id {
        out.push_str(&format!("  request id: {}\n", clean(id)));
    }
    out
}

/// Text from the server with control characters removed, so that a log line
/// cannot move the cursor or recolour the terminal; and with the invisible
/// format characters removed too, so that a name cannot reorder what is
/// shown around it (bidirectional overrides and isolates) or hide that it
/// differs from another (zero-width characters).
pub fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if (c.is_control() && c != '\t') || is_format(c) {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// The format characters of Unicode (category Cf) and the line and
/// paragraph separators: none is meant to be seen, and some change how
/// the text around them is shown.
fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Prints rows under headers, in columns as wide as their widest cell.
pub fn table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|c| clean(c)).collect())
        .collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let line = |cells: Vec<&str>| {
        let mut out = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i + 1 == cells.len() {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<width$}  ", width = widths[i]));
            }
        }
        println!("{}", out.trim_end());
    };
    line(headers.to_vec());
    for row in &rows {
        line(row.iter().map(String::as_str).collect());
    }
}

/// `-` for a value that is not set.
pub fn opt<T: ToString>(value: Option<&T>) -> String {
    value.map_or_else(|| "-".to_owned(), ToString::to_string)
}

/// A value of an API enum as the API writes it, for example `crash_loop`.
pub fn word<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => "?".to_owned(),
    }
}

/// Reads one line of an answer from standard input. `None` at its end.
pub fn read_line() -> Option<String> {
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_owned()),
    }
}

/// Asks a yes-or-no question on standard error. No answer means no.
pub fn confirm(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    matches!(
        read_line().as_deref().map(str::trim),
        Some("y" | "Y" | "yes" | "Yes")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invisible_format_characters_are_removed_like_control_characters() {
        for c in [
            '\u{202A}',
            '\u{202B}',
            '\u{202C}',
            '\u{202D}',
            '\u{202E}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{200E}',
            '\u{200F}',
            '\u{FEFF}',
            '\u{2028}',
            '\u{2029}',
            '\u{2060}',
            '\u{00AD}',
            '\u{061C}',
            '\u{E0041}',
            '\u{1B}',
            '\u{7}',
            '\u{9B}',
        ] {
            let text = format!("apac{c}emea");
            assert_eq!(clean(&text), "apac emea", "U+{:04X}", u32::from(c));
        }
        // Text that is meant to be seen is kept, tabs and accents included.
        for text in ["sales-report", "Zürich\tÅland", "東京", "a b"] {
            assert_eq!(clean(text), text);
        }
        // And in a table.
        assert_eq!(clean("\u{202E}gpj.exe"), " gpj.exe");
    }

    #[test]
    fn exit_codes_follow_the_specification() {
        let api = |code| Failure::from(Error::new(code, "x"));
        assert_eq!(api(ErrorCode::RestoreTimeout).exit_code(), 1);
        assert_eq!(api(ErrorCode::ConflictRevision).exit_code(), 1);
        assert_eq!(api(ErrorCode::AuthForbidden).exit_code(), 3);
        assert_eq!(api(ErrorCode::AuthInvalidCredentials).exit_code(), 3);
        assert_eq!(Failure::usage("x").exit_code(), 2);
        assert_eq!(Failure::NotSignedIn("x".into()).exit_code(), 3);
        assert_eq!(Failure::unreachable("x").exit_code(), 4);
    }

    #[test]
    fn an_error_shows_phase_code_fault_log_and_request_id() {
        let body = ErrorBody::from(Error::new(
            ErrorCode::RestorePackageBuildFailed,
            "Building package 'xyz' failed.",
        ))
        .phase(openseat_types::api::Phase::Restore)
        .log_tail(vec!["gcc: error".into()])
        .request_id("0193");
        let text = render_error(&body);
        assert!(text.contains("phase: restore"), "{text}");
        assert!(
            text.contains("code:  restore.package_build_failed"),
            "{text}"
        );
        assert!(text.contains("fault: bundle"), "{text}");
        assert!(text.contains("| gcc: error"), "{text}");
        assert!(text.contains("request id: 0193"), "{text}");
    }

    /// A message may hold lines to copy: they stay lines, set in so that none
    /// passes for a line of the client's own.
    #[test]
    fn a_message_of_several_lines_is_shown_as_lines() {
        let show = |message: &str| {
            let body = ErrorBody::from(Error::new(ErrorCode::InstanceReadinessTimeout, message));
            render_error(&body)
        };
        let text = show("not ready. Add:\n\nif x do\n  y\u{1b}[31m\r\nend\n");
        let start = "error: instance.readiness_timeout: not ready. Add:\n\n    if x do\n      y [31m\n    end\n  code:";
        assert!(text.starts_with(start), "{text}");
        // A long one does not push everything else away.
        let text = show(&"x\n".repeat(5000));
        assert!(text.lines().count() < 40, "{}", text.lines().count());
        assert!(text.len() < 2000, "{}", text.len());
        assert!(text.contains("... (`--json` shows all of it)\n"), "{text}");
    }

    #[test]
    fn control_characters_from_the_server_are_not_printed() {
        assert_eq!(clean("a\x1b[31mb\rc"), "a [31mb c");
    }
}
