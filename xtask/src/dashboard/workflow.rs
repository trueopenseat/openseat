//! What `dashboard.yml` has to keep to. About forty crates run code while the
//! dashboard is compiled, so its jobs have nothing to take and no way to send
//! it, and everything that runs such code stands behind the wall. The file is
//! read as the lines it has; a form that is not known here is refused.

/// The workflow, in the repository.
pub const FILE: &str = ".github/workflows/dashboard.yml";

const WALL: &str = "scripts/dashboard-wall.sh run ";
const PROBE: &str = "scripts/dashboard-wall.sh probe";

/// The commands that run outside the wall, before the probe. None of them runs
/// code of a crate of the dashboard.
const OUTSIDE: &[&str] = &[
    "id",
    "lscpu",
    "cargo build --package xtask --locked",
    "target/debug/xtask dashboard --fetch",
    "target/debug/xtask dashboard --fetch --here",
    "cargo fetch --locked",
    "cargo clippy --version",
    "mkdir target",
];

/// The actions, each at a commit. None of them keeps a cache.
const CHECKOUT: &str = "actions/checkout";
const ACTIONS: &[&str] = &[CHECKOUT, "actions/upload-artifact"];

/// What no line has, comments aside: a way to a secret or a token, to more
/// rights, to a cache, or to a run that has them.
const REFUSED: &[&str] = &[
    "secrets",
    "github.token",
    "github_token",
    "id-token",
    "write-all",
    ": write",
    "cache",
    "pull_request_target",
    "workflow_run",
    "self-hosted",
    "environment:",
    "container:",
    "services:",
    "shell:",
    "github_env",
    "github_path",
];

pub fn check(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .collect();
    for line in &lines {
        let lower = line.to_lowercase();
        for word in REFUSED.iter().filter(|word| lower.contains(**word)) {
            problems.push(format!("`{word}` in `{}`", line.trim()));
        }
    }
    let permissions = lines.iter().filter(|l| l.trim() == "permissions:").count();
    if permissions != 1 || !text.contains("\npermissions:\n  contents: read\n\n") {
        problems.push("the permissions are not `contents: read` alone".to_owned());
    }

    let steps = match steps(&lines) {
        Ok(steps) => steps,
        Err(problem) => {
            problems.push(problem);
            return problems;
        }
    };
    let mut runs = 0;
    let mut job = "";
    // Within a job: whether the wall was proved.
    let mut proved = false;
    for step in &steps {
        if step.job != job {
            job = step.job;
            proved = false;
        }
        if let Some(uses) = step.uses {
            let (name, pin) = uses.split_once('@').unwrap_or((uses, ""));
            let commit = pin.split(' ').next().unwrap_or_default();
            let pinned = commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
            if !ACTIONS.contains(&name) || !pinned {
                problems.push(format!(
                    "the action `{uses}` is not one of ours at a commit"
                ));
            }
            if name == CHECKOUT && !step.lines.contains(&"persist-credentials: false") {
                problems.push(format!("the checkout of `{job}` leaves its token behind"));
            }
            continue;
        }
        if step.commands.is_empty() {
            problems.push(format!("a step of `{job}` does nothing that we can read"));
        }
        for command in &step.commands {
            runs += 1;
            if command.contains("${{") {
                problems.push(format!("a value is put into the command `{command}`"));
            }
            if command == PROBE {
                proved = true;
                if step
                    .lines
                    .iter()
                    .any(|l| l.starts_with("if:") || l.starts_with("continue-on-error:"))
                {
                    problems.push(format!("the probe of `{job}` may be left out"));
                }
            } else if let Some(behind) = command.strip_prefix(WALL) {
                if !proved {
                    problems.push(format!("`{command}` runs before the wall is proved"));
                }
                // A second command would run outside.
                if behind.contains([';', '&', '|', '`', '$', '<', '>', '(']) {
                    problems.push(format!("`{command}` is more than one command"));
                }
            } else if !OUTSIDE.contains(&command.as_str()) {
                problems.push(format!("`{command}` runs outside the wall"));
            } else if proved {
                problems.push(format!(
                    "`{command}` runs outside the wall, after what is behind it"
                ));
            }
        }
    }
    if runs == 0 {
        problems.push("there is no command".to_owned());
    }
    problems.iter().map(|p| format!("{FILE}: {p}")).collect()
}

struct Step<'a> {
    job: &'a str,
    /// Its own keys, without blanks.
    lines: Vec<&'a str>,
    uses: Option<&'a str>,
    /// Each command on one line.
    commands: Vec<String>,
}

fn steps<'a>(lines: &[&'a str]) -> Result<Vec<Step<'a>>, String> {
    let depth = |line: &str| line.len() - line.trim_start().len();
    let mut steps: Vec<Step> = Vec::new();
    let mut job = "";
    let mut in_steps = false;
    let mut at = 0;
    while let Some(&line) = lines.get(at) {
        at += 1;
        let text = line.trim();
        match depth(line) {
            0 => in_steps = false,
            2 => {
                job = text.trim_end_matches(':');
                in_steps = false;
            }
            4 => in_steps = text == "steps:",
            _ if !in_steps => {
                if text.starts_with("run:") || text.starts_with("uses:") {
                    return Err(format!("`{text}` stands outside the steps"));
                }
            }
            deep => {
                let (text, first) = match text.strip_prefix("- ") {
                    Some(text) if deep == 6 => (text, true),
                    _ => (text, false),
                };
                if first {
                    steps.push(Step {
                        job,
                        lines: Vec::new(),
                        uses: None,
                        commands: Vec::new(),
                    });
                }
                let Some(step) = steps.last_mut() else {
                    return Err(format!("`{text}` belongs to no step"));
                };
                step.lines.push(text);
                // The keys of a step stand at eight blanks, or behind its `- `.
                let key = first || deep == 8;
                if let Some(uses) = text.strip_prefix("uses: ").filter(|_| key) {
                    step.uses = Some(uses);
                } else if let Some(run) = text.strip_prefix("run:").filter(|_| key) {
                    let mut block = Vec::new();
                    while let Some(next) = lines.get(at).filter(|next| depth(next) > 8) {
                        block.push(next.trim());
                        at += 1;
                    }
                    match run.trim() {
                        "|" => step.commands.extend(block.iter().map(|l| (*l).to_owned())),
                        ">-" => step.commands.push(block.join(" ")),
                        one if block.is_empty() && !one.starts_with(['|', '>']) => {
                            step.commands.push(one.to_owned());
                        }
                        other => return Err(format!("`run: {other}` is a form we do not know")),
                    }
                }
            }
        }
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::super::place::INPUTS;
    use super::super::{COMMITTED, repository};
    use super::*;

    fn real() -> String {
        std::fs::read_to_string(repository().unwrap().join(FILE)).unwrap()
    }

    /// The problems when the first `a` of the file is `b`.
    fn changed(a: &str, b: &str) -> String {
        let text = real();
        assert!(text.contains(a), "the workflow has no `{a}`");
        check(&text.replacen(a, b, 1)).join("\n")
    }

    #[test]
    fn the_workflow_has_no_secret_no_cache_and_no_credentials() {
        assert_eq!(check(&real()), Vec::<String>::new());
        for (a, b, why) in [
            (
                "          persist-credentials: false\n",
                "          fetch-depth: 1\n",
                "leaves its token",
            ),
            (
                "persist-credentials: false",
                "persist-credentials: true",
                "leaves its token",
            ),
            (
                "  contents: read\n",
                "  contents: write\n",
                "the permissions",
            ),
            ("permissions:\n  contents: read\n", "", "the permissions"),
            (
                "    steps:",
                "    permissions:\n      packages: read\n    steps:",
                "the permissions",
            ),
            (
                "CARGO_INCREMENTAL: \"0\"",
                "TOKEN: ${{ secrets.TOKEN }}",
                "`secrets`",
            ),
            (
                "CARGO_INCREMENTAL: \"0\"",
                "TOKEN: ${{ github.token }}",
                "`github.token`",
            ),
            (
                "  pull_request:",
                "  pull_request_target:",
                "`pull_request_target`",
            ),
            (
                "      - name: The machine",
                "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n      - name: The machine",
                "`cache`",
            ),
            (
                "      - name: The machine",
                "      - uses: other/action@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n      - name: The machine",
                "is not one of ours",
            ),
            (
                "@93cb6efe18208431cddfb8368fd83d5badbf9bfd # v5.0.1",
                "@v5",
                "is not one of ours",
            ),
        ] {
            let problems = changed(a, b);
            assert!(problems.contains(why), "{b}: {problems}");
        }
    }

    #[test]
    fn what_runs_code_of_crates_is_behind_the_wall() {
        let text = real();
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .collect();
        let steps = steps(&lines).unwrap();
        let all: Vec<&String> = steps.iter().flat_map(|s| &s.commands).collect();
        for needed in [
            "xtask dashboard --check --offline",
            "cargo clippy --manifest-path",
            "cargo test --manifest-path",
            "xtask dashboard --here --offline",
        ] {
            let of: Vec<_> = all.iter().filter(|c| c.contains(needed)).collect();
            assert!(!of.is_empty(), "{needed}");
            assert!(of.iter().all(|c| c.starts_with(WALL)), "{needed}");
        }
        let check_step = "target/debug/xtask dashboard --check --offline";
        for (a, b, why) in [
            (
                "scripts/dashboard-wall.sh run --write /var/tmp/openseat-dashboard --\n          target",
                "target",
                "runs outside the wall",
            ),
            (
                "        run: scripts/dashboard-wall.sh probe",
                "        run: id",
                "before the wall is proved",
            ),
            (
                "        run: scripts/dashboard-wall.sh probe",
                "        continue-on-error: true\n        run: scripts/dashboard-wall.sh probe",
                "may be left out",
            ),
            (
                "          lscpu",
                "          lscpu\n          cargo build",
                "`cargo build` runs outside",
            ),
            (
                check_step,
                "target/debug/xtask dashboard --check --offline; id",
                "more than one command",
            ),
            (check_step, "id && cargo test", "more than one command"),
            (
                "          lscpu",
                "          echo ${{ github.ref }}",
                "a value is put",
            ),
            (
                "        run: |\n          id",
                "        run: >\n          id",
                "a form we do not know",
            ),
            (
                "      - name: The built files, to look",
                "      - run: cargo fetch --locked\n      - name: The built files, to look",
                "after what is behind it",
            ),
            (
                "      - name: The built files, to look",
                "      - name: Other\n        shell: bash\n        run: id\n      - name: The built files, to look",
                "`shell:`",
            ),
        ] {
            let problems = changed(a, b);
            assert!(problems.contains(why), "{b}: {problems}");
        }
        assert!(!check("").is_empty());
    }

    /// The wall is proved by its probe when the workflow runs; that it is still
    /// asked for everything is read here.
    #[test]
    fn the_wall_has_all_its_parts() {
        let script = repository().unwrap().join("scripts/dashboard-wall.sh");
        let script = std::fs::read_to_string(script).unwrap();
        let code: Vec<&str> = script
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect();
        let code = code.join("\n");
        for part in [
            " unshare --net --mount --pid --fork --kill-child --mount-proc -- ",
            " --clear-groups --no-new-privs ",
            " --inh-caps=-all --ambient-caps=-all --bounding-set=-all -- ",
            " tmpfs /run\n",
            " tmpfs /tmp\n",
            "mount -o remount,bind,ro \"$target\"",
            " env -i HOME=",
        ] {
            assert_eq!(code.matches(part).count(), 1, "{part}");
        }
    }

    /// A change of what the build reads, or of what it is compared with, starts
    /// the workflow.
    #[test]
    fn the_workflow_runs_when_an_input_changes() {
        let text = real();
        let lists: Vec<Vec<&str>> = text
            .split("    paths:\n")
            .skip(1)
            .map(|rest| {
                rest.lines()
                    .map_while(|l| l.strip_prefix("      - \"")?.strip_suffix('"'))
                    .collect()
            })
            .collect();
        assert_eq!(lists.len(), 2, "a push and a pull request");
        assert_eq!(lists[0], lists[1]);
        let covered = |path: &str| {
            lists[0]
                .iter()
                .any(|pattern| match pattern.strip_suffix("/**") {
                    Some(dir) => path == dir || path.starts_with(&format!("{dir}/")),
                    None => *pattern == path,
                })
        };
        for path in INPUTS.iter().chain(&[
            COMMITTED,
            FILE,
            "xtask/src/dashboard/build.rs",
            "dashboard/glue-allow.txt",
        ]) {
            assert!(covered(path), "{path}");
        }
        let without: Vec<&&str> = lists[0].iter().filter(|p| p.starts_with('!')).collect();
        assert_eq!(without, [&"!dashboard/src/**"]);
        assert!(!INPUTS.iter().any(|path| path.starts_with("dashboard/src")));
    }
}
