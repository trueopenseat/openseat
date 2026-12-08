//! Every write of the Postgres store goes through a transaction, which the
//! `hub` lease fences (C56, C57(1)): no transaction begins once the local
//! deadline has passed, and none commits unless the lease row, read last,
//! still names this holder. This test reads the store's source, so that a
//! write method added later is caught without anyone listing it:
//!
//! - every method of a repository that runs a transaction
//!   (`with_retry!`) is in `kinds.rs`, whose test on a server runs it and
//!   checks that it begins a transaction;
//! - every other method of a repository sends no `INSERT`, `UPDATE` or
//!   `DELETE` and calls no `execute`: it only reads;
//! - the store's read helpers, which run outside a transaction, are never
//!   given a writing statement;
//! - the one writer outside the repositories, the copy of `db copy`
//!   (`copy.rs`, piece 5.1-D1), is an exception this file names: it runs
//!   one transaction of its own, which begins only while the store holds
//!   the lease and before its local deadline, and whose `COMMIT` follows
//!   the read of the lease row. Its writing statements are sent nowhere
//!   else.
//!
//! A handle "as" a member (stage 5, piece 5.2a1; C81, C96) is fenced by
//! the member's row in place of the lease's, and by a local deadline that
//! only a heartbeat of the member's hold moves on. The last test here
//! reads that from the source too.
//!
//! What it cannot see (C58(4), C59(9)): a statement that only locks rows
//! (`SELECT … FOR UPDATE`, `FOR SHARE`) is not counted as a write here.
//! Sent outside a `BEGIN READ WRITE` transaction, the server refuses it on
//! the store's read-only sessions (SQLSTATE 25006); this test does not
//! find such a call. Nor does it see a statement built at run time from
//! pieces that are not a constant or a literal of `sql("…")`.

#![cfg(feature = "postgres")]

use openseat_store::postgres::kinds::KINDS;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn sources() -> BTreeMap<String, String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/postgres");
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            files.insert(name, std::fs::read_to_string(&path).unwrap());
        }
    }
    assert!(files.len() > 20, "the store's sources were not found");
    files
}

/// The statements written as `const NAME: &str = "...";`, by name.
fn statements(files: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for text in files.values() {
        let mut rest = text.as_str();
        while let Some(at) = rest.find("const ") {
            rest = &rest[at + "const ".len()..];
            let Some(colon) = rest.find(':') else { break };
            let name = rest[..colon].trim();
            if !name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            {
                continue;
            }
            let after = rest[colon + 1..].trim_start();
            let Some(body) = after.strip_prefix("&str =") else {
                continue;
            };
            let body = body.trim_start();
            let Some(body) = body.strip_prefix('"') else {
                continue;
            };
            let Some(end) = body.find("\";") else { break };
            found.insert(name.to_owned(), body[..end].to_owned());
        }
    }
    found
}

/// The statements written in place, as `sql("...")`.
fn inline(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("sql(\"") {
        rest = &rest[at + "sql(\"".len()..];
        let end = rest.find('"').unwrap_or(rest.len());
        found.push(&rest[..end]);
        rest = &rest[end..];
    }
    found
}

/// Whether a statement changes rows: `FOR UPDATE` and its kin only lock.
fn writes(statement: &str) -> bool {
    if statement.contains("INSERT INTO") || statement.contains("DELETE FROM") {
        return true;
    }
    let words: Vec<&str> = statement.split_whitespace().collect();
    words
        .iter()
        .enumerate()
        .any(|(at, word)| *word == "UPDATE" && (at == 0 || !matches!(words[at - 1], "FOR" | "KEY")))
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `name` appears in `text` as a whole word.
fn names(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + name.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

/// The methods of every `impl <Repo> for PgStore`, with their bodies.
fn repository_methods(files: &BTreeMap<String, String>) -> Vec<(String, String, String)> {
    let mut methods = Vec::new();
    for (file, text) in files {
        let mut rest = text.as_str();
        while let Some(at) = rest.find("\nimpl ") {
            rest = &rest[at + 1..];
            let header_end = rest.find('\n').unwrap_or(rest.len());
            let header = &rest[..header_end];
            let block_end = rest.find("\n}\n").unwrap_or(rest.len());
            let block = &rest[header_end..block_end];
            rest = &rest[block_end..];
            if !(header.ends_with(" for PgStore {") && header.contains("Repo")) {
                continue;
            }
            let mut starts: Vec<usize> = block
                .match_indices("\n    fn ")
                .chain(block.match_indices("\n    async fn "))
                .map(|(at, _)| at)
                .collect();
            starts.sort_unstable();
            for (n, start) in starts.iter().enumerate() {
                let end = starts.get(n + 1).copied().unwrap_or(block.len());
                let body = &block[*start..end];
                let name: String = body
                    .trim_start()
                    .trim_start_matches("async ")
                    .trim_start_matches("fn ")
                    .chars()
                    .take_while(|c| is_word_char(*c))
                    .collect();
                methods.push((file.clone(), name, body.to_owned()));
            }
        }
    }
    methods
}

#[test]
fn every_write_of_the_postgres_store_runs_in_a_fenced_transaction() {
    let files = sources();
    let statements = statements(&files);
    assert!(statements.len() > 100, "the statements were not found");
    let writing: Vec<&String> = statements
        .iter()
        .filter(|(_, text)| writes(text))
        .map(|(name, _)| name)
        .collect();
    let kinds: BTreeSet<&str> = KINDS.iter().map(|(name, _, _)| *name).collect();
    let methods = repository_methods(&files);
    assert!(methods.len() > 200, "the repositories were not found");
    let mut problems = Vec::new();
    for (file, name, body) in &methods {
        if body.contains("with_retry!") {
            if !kinds.contains(name.as_str()) {
                problems.push(format!(
                    "{file}: `{name}` runs a transaction but is not in kinds.rs"
                ));
            }
            continue;
        }
        if kinds.contains(name.as_str()) {
            // Through a helper or a macro that runs the transaction; the
            // kinds test checks on a server that it begins one.
            continue;
        }
        for statement in &writing {
            if names(body, statement) {
                problems.push(format!(
                    "{file}: `{name}` sends `{statement}`, a write, outside a transaction"
                ));
            }
        }
        for statement in inline(body) {
            if writes(statement) {
                problems.push(format!(
                    "{file}: `{name}` sends a write outside a transaction: {statement}"
                ));
            }
        }
        if body.contains(".execute(") {
            problems.push(format!("{file}: `{name}` executes outside a transaction"));
        }
    }
    // The read helpers run on a connection of the pool, outside any
    // transaction.
    for (file, text) in &files {
        for helper in ["fetch_opt(", "fetch_list(", "fetch_one(", ".rows("] {
            for (at, _) in text.match_indices(helper) {
                let call = &text[at..text.len().min(at + 400)];
                let call = &call[..call.find(".await").unwrap_or(call.len())];
                if inline(call).into_iter().any(writes) {
                    problems.push(format!(
                        "{file}: a write is sent through `{helper}`, outside a transaction"
                    ));
                }
                for statement in &writing {
                    if names(call, statement) {
                        problems.push(format!(
                            "{file}: `{statement}`, a write, is sent through `{helper}`, \
                             outside a transaction"
                        ));
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn the_scan_finds_a_write_outside_a_transaction() {
    // The checks above, on text that breaks them.
    assert!(writes("UPDATE spaces SET name = $1"));
    assert!(writes("WITH x AS (DELETE FROM runs RETURNING id) SELECT 1"));
    assert!(!writes(
        "SELECT 1 FROM spaces WHERE id = $1 FOR NO KEY UPDATE"
    ));
    assert!(!writes("SELECT 1 FROM spaces FOR UPDATE"));
    let mut files = BTreeMap::new();
    files.insert(
        "x.rs".to_owned(),
        "const SET_NAME: &str = \"UPDATE spaces SET name = $1\";\n\
         \nimpl SpaceRepo for PgStore {\n    async fn rename(&self) {\n        \
         self.fetch_opt(sql(SET_NAME), from).await\n    }\n}\n"
            .to_owned(),
    );
    let statements = statements(&files);
    assert!(writes(&statements["SET_NAME"]));
    let methods = repository_methods(&files);
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0].1, "rename");
    assert!(names(&methods[0].2, "SET_NAME"));
    assert_eq!(
        inline("self.rows(sql(\"DELETE FROM runs\")).await"),
        ["DELETE FROM runs"]
    );
}

/// The body of `fn name` in `text`, up to the next function.
fn function<'a>(text: &'a str, name: &str) -> &'a str {
    let start = text
        .find(&format!("fn {name}("))
        .unwrap_or_else(|| panic!("`{name}` was not found"));
    let rest = &text[start..];
    let end = rest[1..]
        .find("\n    pub async fn ")
        .map_or(rest.len(), |at| at + 1);
    let end = rest[1..]
        .find("\n    async fn ")
        .map_or(end, |at| end.min(at + 1));
    &rest[..end]
}

/// Where `what` first appears in `body`.
fn at(body: &str, what: &str) -> usize {
    body.find(what)
        .unwrap_or_else(|| panic!("`{what}` is not in the copy's code"))
}

#[test]
fn the_copy_writes_through_its_own_fenced_transaction_only() {
    let files = sources();
    let copy = &files["copy.rs"];
    let statements = statements(&files);
    // The copy's own statements that write: sent from copy.rs only.
    let own: BTreeMap<&String, &String> = statements
        .iter()
        .filter(|(name, text)| writes(text) && names(copy, name))
        .collect();
    assert!(own.len() >= 3, "the copy's writes were not found: {own:?}");
    for (file, text) in &files {
        if file == "copy.rs" {
            continue;
        }
        for name in own.keys() {
            assert!(!names(text, name), "{file} sends the copy's `{name}`");
        }
        // The rows are inserted by a statement built from the list of
        // tables, which only the copy builds.
        assert!(
            !text.contains("insert_unnest"),
            "{file} builds the copy's insert"
        );
    }
    // It begins only under the lease, before the local deadline, and
    // empties nothing before it has looked that the target is empty.
    let begin = function(copy, "begin_import");
    let first_write = own
        .keys()
        .map(|name| at(begin, name))
        .min()
        .expect("the copy empties the counters");
    assert!(at(begin, "server_check()") < at(begin, "lease_connection()"));
    assert!(at(begin, "self.fence()?") < at(begin, "lease_connection()"));
    assert!(at(begin, "BEGIN") < first_write);
    assert!(at(begin, "refuse_rows()") < first_write);
    // Its `COMMIT` follows the local deadline's check and the read of the
    // lease row, and is sent only when the row names this holder.
    let commit = function(copy, "commit");
    let sent = at(commit, "sql(COMMIT)");
    assert!(at(commit, "store.fence()") < sent);
    assert!(at(commit, "read_lease_for_commit(") < sent);
    assert!(at(commit, "Ok(Some(true)) => {}") < sent);
    // Rows go in only through the import, inside that transaction.
    let import = function(copy, "import");
    assert!(import.contains("insert_unnest"));
    assert!(!import.contains("BEGIN") && !import.contains("COMMIT"));
}

/// Every source file of the store, by its path under `src`.
fn all_sources() -> BTreeMap<String, String> {
    fn walk(dir: &Path, root: &Path, files: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, files);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                files.insert(name, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = BTreeMap::new();
    walk(&root, &root, &mut files);
    files
}

/// The local check of a member's handles is moved by a heartbeat of its
/// hold that succeeded, and by nothing else (C96): no public function of
/// the store moves it. And a member's transaction commits only after the
/// member's row was read, with the member's lock taken last.
#[test]
fn a_member_s_local_check_is_moved_by_its_hold_s_heartbeat_alone() {
    let files = all_sources();
    // The one function that moves the deadline is not public, and is
    // called once.
    let mut uses = Vec::new();
    for (file, text) in &files {
        for (at, _) in text.match_indices("member_beat_until(") {
            let line_start = text[..at].rfind('\n').map_or(0, |n| n + 1);
            uses.push((file.as_str(), text[line_start..at].trim().to_owned()));
        }
    }
    assert_eq!(
        uses,
        vec![
            ("postgres/leases.rs", "pub(crate) fn".to_owned()),
            ("postgres/members.rs", ".".to_owned()),
        ],
        "who moves a member's local deadline"
    );
    let members = &files["postgres/members.rs"];
    let hold = &members[at(members, "impl PgMemberHold {")..];
    let beat = function(hold, "beat");
    let moved = at(beat, "member_beat_until(");
    // Only for an answer that names the member as not ended, and counted
    // from the clock read before the heartbeat was sent.
    assert!(at(beat, "let sent_ms = self.store.clock_ms();") < at(beat, "beat_on("));
    assert!(at(beat, "Some(row) => {") < moved);
    assert!(at(beat, "None => {") > moved);
    assert!(beat[at(beat, "None => {")..].contains("self.fence.shut()"));
    // A fence is made for a member in two places: the hold's, with a
    // deadline, and `as_member`'s, without one.
    let made: Vec<&str> = files
        .iter()
        .filter(|(_, text)| text.contains("Fence::of_member("))
        .map(|(file, _)| file.as_str())
        .collect();
    assert_eq!(made, ["postgres/members.rs", "postgres/mod.rs"]);
    let leases = &files["postgres/leases.rs"];
    let fence = &leases[at(leases, "pub(crate) struct Fence {")..];
    let fence = &fence[..at(fence, "\n}\n")];
    assert!(!fence.contains("pub "), "a field of the fence is public");
    for private in [
        "fn open_until(",
        "pub(crate) fn shut(",
        "pub(crate) fn of_member(",
    ] {
        assert!(leases.contains(&format!("    {private}")), "{private}");
    }
    assert!(!leases.contains("pub fn member_beat_until"));
    // Once shut, a fence is not opened by a heartbeat.
    let until = function(leases, "member_beat_until");
    assert!(until.contains("(now != 0).then_some("));

    // The end of a writing transaction: the local check, the leases the
    // handle writes under, then the member's lock and row, then only the
    // commit.
    let tx = &files["postgres/tx.rs"];
    let end = &tx[at(tx, "pub(crate) async fn end<T>(")..];
    let commit = at(end, "tx.commit().await?");
    let local = at(end, "self.store.fence_for(self.method)");
    let under = at(end, "self.lease_held(lease)");
    let server = at(end, "check_for_commit(&fence, &mut self.tx)");
    assert!(local < under && under < server && server < commit);
    let check = function(leases, "check_for_commit");
    assert!(at(check, "sql(MEMBER_GATE_SHARED)") < at(check, "sql(MEMBER_CHECK)"));
    assert!(at(check, "sql(STALLED_WRITER)") < at(check, "sql(MEMBER_GATE_SHARED)"));
    // And its beginning: no transaction begins past the local check.
    let begin = &tx[at(tx, "pub(crate) async fn begin(")..];
    assert!(at(begin, "store.fence_for(method)?") < at(begin, "BEGIN_WRITING"));
}
