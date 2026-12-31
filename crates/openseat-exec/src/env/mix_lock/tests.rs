use super::*;

/// The lockfile of a project as `mix phx.new` makes it, written by
/// `mix deps.get` of Elixir 1.18 with Hex 2.
const PHOENIX: &str = include_str!("../../../tests/fixtures/mix-lock/phoenix.lock");

const SUM: &str = "17a63581cf2e832a238287f5fe6811e8ca1f333249f1376ad653164a3c4770d4";
const REV: &str = "0435d4ca364a608cc75e2f8683d374e55abbae26";
const ICONS: &str = "https://github.com/tailwindlabs/heroicons.git";

/// A lockfile with one Hex package, in the form Hex 2 writes.
fn hex(app: &str, name: &str, version: &str, sum: &str) -> String {
    format!(
        "%{{\n  \"{app}\": {{:hex, :{name}, \"{version}\", \"{SUM}\", [:mix], [{{:plug, \"~> 1.18\", [hex: :plug, repo: \"hexpm\", optional: false]}}], \"hexpm\", \"{sum}\"}},\n}}\n"
    )
}

/// A lockfile with one Git dependency; `options` is the inside of its list.
fn git(url: &str, rev: &str, options: &str) -> String {
    format!("%{{\n  \"icons\": {{:git, \"{url}\", \"{rev}\", [{options}]}},\n}}\n")
}

#[track_caller]
fn refused(text: &str, words: &str) {
    let e = read(text).expect_err(text);
    assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{text}");
    assert!(e.message.contains(words), "{text}: {}", e.message);
}

#[test]
fn a_phoenix_lockfile_is_read() {
    let lock = read(PHOENIX).unwrap();
    assert_eq!((lock.hex.len(), lock.git.len()), (43, 2));
    let bandit = lock.hex.iter().find(|p| p.app == "bandit").unwrap();
    assert_eq!((bandit.name.as_str(), bandit.sha256.len()), ("bandit", 64));
    let icons = lock.git.iter().find(|p| p.app == "heroicons").unwrap();
    assert_eq!((icons.url.as_str(), icons.rev.as_str()), (ICONS, REV));
    assert_eq!(icons.sparse.as_deref(), Some("optimized"));
    assert!(lock.hex.is_sorted_by_key(|p| &p.app));
    assert!(lock.git.is_sorted_by_key(|p| &p.app));
}

#[test]
fn the_checksum_is_the_outer_one() {
    // The inner checksum, the fourth element, covers only a part of the
    // archive; the last one covers the file that is downloaded.
    let lock = read(PHOENIX).unwrap();
    let telemetry = lock.hex.iter().find(|p| p.app == "telemetry").unwrap();
    assert_eq!(telemetry.sha256, SUM);
}

#[test]
fn an_application_named_unlike_its_package_keeps_both_names() {
    let lock = read(&hex("foo", "foo_ex", "1.2.3", SUM)).unwrap();
    assert_eq!(
        (lock.hex[0].app.as_str(), lock.hex[0].name.as_str()),
        ("foo", "foo_ex")
    );
}

#[test]
fn every_form_of_data_is_read() {
    assert_eq!(read("%{}\n").unwrap(), read(" %{ } ").unwrap());
    let text = format!(
        "%{{\r\n\t\"b\" => {{:hex, :\"b\", \"1.0.0-rc.1+x\", nil, [], [{{:c, \"a\\\"b\\\\c\\n\\té#\", [\"odd-key\": :\"odd atom\", n: -12, yes: true, no: false, none: nil, m: %{{\"k\" => [1, 2,], \"l\": {{}}}}]}}], \"hexpm\", \"{SUM}\",}},\r\n  \"a\": {{:git, \"{ICONS}\", \"{REV}\", []}}\r\n}}"
    );
    let lock = read(&text).unwrap();
    assert_eq!(lock.hex[0].version, "1.0.0-rc.1+x");
    assert_eq!(
        (lock.git[0].app.as_str(), &lock.git[0].sparse),
        ("a", &None)
    );
}

#[test]
fn what_is_not_data_or_not_accepted_is_refused_all_at_once() {
    for text in [
        "",
        "%{\"a\" => System.halt()}",
        "%{\"a\": fn -> 1 end}",
        "%{\"a\": \"#{1}\"}",
        "%{\"a\": ~s(x)}",
        "%{",
        "[1]",
        "%{\"a\": @x}",
        "%{\"a\": 1.5}",
        "%{\"a\": 0x1}",
        "%{\"a\": ?a}",
        "%{\"a\": 'x'}",
        "%{\"a\": x}",
        "%{\"a\": Foo}",
        "%{\"a\": <<1>>}",
        "%{\"a\": \"x\" <> \"y\"}",
        "%{\"a\": \"\"\"\nx\n\"\"\"}",
        "%{\"a\": \"\\x41\"}",
        "%{\"a\": \"\\#{1}\"}",
        "%{\"a\": \"x}",
        "%{\"a\": :}",
        "%{\"a\": :\"#{1}\"}",
        "%{\"a\"::b}",
        "%{\"a\": [b::c]}",
        "%{\"a\": [1 2]}",
        "%{\"a\": [,]}",
        "%{\"a\": {1]}",
        "%{\"a\"}",
        "%{a: 1}",
        "%{:a => 1}",
        "%{%{} | \"a\": 1}",
        "%Foo{}",
        "%{} # comment",
        "%{}; System.halt()",
        "\u{feff}%{}",
    ] {
        assert_eq!(
            read(text).unwrap_err().code,
            ErrorCode::RestoreUnsupportedSource,
            "{text}"
        );
    }
    let three_bad = format!(
        "%{{\n  \"secret_pkg\": {{:hex, :secret_pkg, \"1.0.0\", \"{SUM}\", [:mix], [], \"hexpm:acme\", \"{SUM}\"}},\n  \"old_pkg\": {{:hex, :old_pkg, \"1.0.0\", \"{SUM}\", [:mix], [], \"hexpm\"}},\n  \"nested\": {{:git, \"{ICONS}\", \"{REV}\", [submodules: true]}},\n  \"good\": {{:git, \"{ICONS}\", \"{REV}\", []}},\n}}\n"
    );
    let e = read(&three_bad).unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource);
    for words in [
        "`secret_pkg` comes from the private repository `hexpm:acme`",
        "`old_pkg` has no outer checksum",
        "`nested` asks for Git submodules",
    ] {
        assert!(e.message.contains(words), "{}", e.message);
    }
    assert!(!e.message.contains("`good`"), "{}", e.message);
}

#[test]
fn a_fault_of_the_text_names_its_line() {
    refused("%{\n  \"a\": 1,\n  \"b\": run()\n}", "line 3");
    refused("%{\n  \"a\": 1,\n", "ends too early");
    refused(
        "%{\n<<<<<<< HEAD\n  \"a\": 1,\n=======\n>>>>>>> x\n}",
        "merge conflict",
    );
}

#[test]
fn an_entry_of_an_older_hex_is_refused_by_name() {
    // Hex wrote 3 elements first, then added the inner checksum, the build
    // tools, the dependencies, the repository and the outer checksum.
    let parts = [
        ":hex",
        ":old_pkg",
        "\"1.0.0\"",
        &format!("\"{SUM}\""),
        "[:mix]",
        "[]",
        "\"hexpm\"",
    ];
    for count in 3..=7 {
        refused(
            &format!("%{{\"old_pkg\": {{{}}}}}", parts[..count].join(", ")),
            "`old_pkg` has no outer checksum: run `mix deps.get`",
        );
    }
    for count in 1..=2 {
        refused(
            &format!("%{{\"old_pkg\": {{{}}}}}", parts[..count].join(", ")),
            "`old_pkg`",
        );
    }
}

#[test]
fn an_entry_of_a_newer_hex_has_a_code_of_its_own() {
    let newer = hex("new_pkg", "new_pkg", "1.0.0", SUM).replace("\"},\n}", "\", :more},\n}");
    let e = read(&newer).unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreLockfileVersion);
    assert!(e.message.contains("`new_pkg`"), "{}", e.message);
    // With another fault beside it, both are named.
    let both = newer.replace("%{", "%{\n  \"other\": {:hg, \"x\"},");
    refused(&both, "`new_pkg`");
    refused(&both, "`other`");
}

#[test]
fn the_fields_of_a_hex_package_are_checked() {
    let long = "a".repeat(128);
    assert!(read(&hex(&long, &long, &"1".repeat(128), SUM)).is_ok());
    let longer = "a".repeat(129);
    for name in ["Foo", "1foo", "_foo", "foo-bar", "../x", "", "é", &longer] {
        refused(&hex(name, "foo", "1.0.0", SUM), "its application name");
        refused(
            &hex("foo", &format!("\"{name}\""), "1.0.0", SUM),
            "`foo` has a package name",
        );
    }
    for version in ["", "1/2", "1 0", "1.0\\n", "é", &"1".repeat(129)] {
        refused(&hex("foo", "foo", version, SUM), "`foo` has a version");
    }
    for sum in [
        "",
        &SUM[1..],
        &SUM.to_uppercase(),
        &format!("{SUM}0"),
        &"g".repeat(64),
    ] {
        refused(
            &hex("foo", "foo", "1.0.0", sum),
            "`foo` has an outer checksum",
        );
    }
    refused(
        "%{\"foo\": {:hex, \"foo\", 1, nil, [], [], nil, {}}}",
        "`foo` has a package name",
    );
}

#[test]
fn the_fields_of_a_git_dependency_are_checked() {
    for rev in [REV.to_owned(), SUM.to_owned()] {
        assert_eq!(read(&git(ICONS, &rev, "")).unwrap().git[0].rev, rev);
    }
    for rev in [
        "",
        "main",
        &REV[1..],
        &REV.to_uppercase(),
        "--upload-pack=x",
    ] {
        refused(&git(ICONS, rev, ""), "`icons` names no full commit");
    }
    for sparse in ["optimized", "packages/bundle", "a..b/c", "a/"] {
        let lock = read(&git(ICONS, REV, &format!("sparse: \"{sparse}\""))).unwrap();
        assert_eq!(lock.git[0].sparse.as_deref(), Some(sparse));
    }
    let long = "a".repeat(1025);
    for path in [
        "", "/etc", "..", "a/../b", "a/..", "a\\\\b", "-x", "a\\nb", "a\\tb", "*", "a/*.js", "a?",
        "[ab]", "a]", "!a", "#a", "a#b", &long,
    ] {
        for option in ["sparse", "subdir"] {
            refused(
                &git(ICONS, REV, &format!("{option}: \"{path}\"")),
                &format!("`icons` has a `{option}` path"),
            );
        }
    }
    refused(&git(ICONS, REV, "sparse: :x"), "`sparse` path");
    // All that Mix records besides; the commit decides, not these.
    for options in [
        "tag: \"v1\", depth: 1",
        "branch: \"main\"",
        "ref: \"v1\", subdir: \"sub/dir\"",
        "submodules: false",
    ] {
        assert!(read(&git(ICONS, REV, options)).is_ok(), "{options}");
    }
    refused(&git(ICONS, REV, "submodules: \"x\""), "submodules");
    refused(&git(ICONS, REV, "config: \"x\""), "option `config`");
    refused(&git(ICONS, REV, "sparse: \"a\", sparse: \"b\""), "twice");
    refused(&git(ICONS, REV, "1"), "`icons`");
    refused(
        &format!("%{{\"icons\": {{:git, \"{ICONS}\", \"{REV}\"}}}}"),
        "`icons`",
    );
}

#[test]
fn the_address_of_a_git_dependency_is_judged_as_other_lockfiles_are() {
    for (url, host) in [
        (ICONS, "github.com"),
        ("https://GitHub.com/a/b.git", "github.com"),
        ("https://git.example.test:443/a", "git.example.test"),
        ("https://192.0.2.7/a", "192.0.2.7"),
    ] {
        let lock = read(&git(url, REV, "")).unwrap();
        assert_eq!(lock.git[0].url, url);
        let e = lock.check("https://repo.hex.pm", &[], &[443]).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
        assert!(e.message.contains(&format!("`{host}`")), "{}", e.message);
        assert_eq!(
            lock.check("https://repo.hex.pm", &[host.to_uppercase()], &[443])
                .unwrap(),
            [host]
        );
    }
    let long = format!("https://github.com/{}", "a".repeat(1024));
    for (url, why) in [
        ("http://github.com/a", "not an https URL"),
        ("HTTPS://github.com/a", "not an https URL"),
        ("git@github.com:a/b.git", "not an https URL"),
        ("ssh://git@github.com/a", "not an https URL"),
        ("git://github.com/a", "not an https URL"),
        ("file:///etc", "not an https URL"),
        ("/etc", "not an https URL"),
        ("ext::sh -c x", "not an https URL"),
        ("-x", "not an https URL"),
        ("", "not an https URL"),
        ("https://", "valid host"),
        ("https:///a", "valid host"),
        ("https://:443/a", "valid host"),
        ("https://-x/a", "valid host"),
        ("https://git.example.test:8443/a", "port"),
        ("https://github.com:/a", "port"),
        ("https://[2001:db8::1]/a", "not a host name"),
        ("https://github.com/a?b=c", "query"),
        ("https://github.com/a#b", "fragment"),
        ("https://github.com/a b", "character"),
        ("https://github.com/a\\nb", "character"),
        ("https://github.com/a\\\\b", "character"),
        ("https://github.com/é", "character"),
        (&long, "longer"),
    ] {
        refused(&git(url, REV, ""), why);
    }
}

#[test]
fn a_secret_in_an_address_is_not_repeated() {
    for url in [
        "https://me:hunter2@github.com/a",
        "https://hunter2@github.com/a",
        "https://github.com/a?token=hunter2",
        "ssh://me:hunter2@github.com/a",
    ] {
        let e = read(&git(url, REV, "")).unwrap_err();
        assert!(e.message.contains("`icons`"), "{}", e.message);
        assert!(!e.message.contains("hunter2"), "{}", e.message);
    }
}

#[test]
fn a_name_that_comes_twice_is_refused() {
    let one = format!("{{:git, \"{ICONS}\", \"{REV}\", []}}");
    for second in ["\"a\":", "\"a\" =>"] {
        refused(
            &format!("%{{\"a\": {one}, {second} {one}}}"),
            "`a` is in the file twice",
        );
    }
}

#[test]
fn another_kind_of_entry_is_refused_by_name() {
    for entry in [
        "nil",
        "1",
        "\"x\"",
        "[]",
        "{}",
        "{:hg, \"x\"}",
        "{\"hex\"}",
        "{:path, \"x\"}",
    ] {
        refused(&format!("%{{\"odd\": {entry}}}"), "`odd`");
    }
}

/// A lockfile of nearly the greatest size: `item(0)`, `item(1)` and so on
/// between `start` and `end`.
fn filled(start: &str, end: &str, item: impl Fn(usize) -> String) -> String {
    let mut text = start.to_owned();
    for n in 0.. {
        let next = item(n);
        if text.len() + next.len() + end.len() > MAX_BYTES {
            break;
        }
        text.push_str(&next);
    }
    text + end
}

/// The message of a refusal, which must be short and come quickly whatever
/// the file holds. It is not printed: it could be very long.
#[track_caller]
fn short_message(what: &str, judge: impl FnOnce() -> Error) -> String {
    let start = std::time::Instant::now();
    let message = judge().message;
    let took = start.elapsed();
    assert!(message.len() <= MAX_MESSAGE, "{what}: {}", message.len());
    // Generous: a debug build on a busy machine needs about a second.
    assert!(
        took < std::time::Duration::from_secs(15),
        "{what}: {took:?}"
    );
    message
}

/// Makes the item of a number.
type Make = fn(usize) -> String;

#[test]
fn many_options_do_not_make_a_long_message() {
    for app in ["icons".to_owned(), "a".repeat(64), "\u{e0001}".repeat(64)] {
        let start = format!("%{{\"{app}\": {{:git, \"{ICONS}\", \"{REV}\", [");
        let options: [(&str, Make); 5] = [
            ("without a name", |_| "1,".into()),
            ("repeated", |_| "tag: 1,".into()),
            ("unknown and repeated", |_| "a: 1,".into()),
            ("unknown and different", |n| format!("o{n}: 1,")),
            ("bad paths", |_| "sparse: 1,".into()),
        ];
        for (what, option) in options {
            let text = filled(&start, "]}}", option);
            let message = short_message(what, || read(&text).unwrap_err());
            // One entry, so at most its name, its address and one option.
            assert!(message.len() < 2000, "{what}: {}", message.len());
        }
    }
}

#[test]
fn many_refused_entries_do_not_make_a_long_message() {
    let same = filled("%{", "}", |n| format!("\"p{n}\": 1,"));
    let message = short_message("same reason", || read(&same).unwrap_err());
    let entries = same.matches(": 1,").count();
    // The advice holds "`path:`", which is no name.
    let named = message.matches("`p").count() - message.matches("`path").count();
    assert!(message.contains("`p0`") && named > 1000, "{named}");
    let rest = format!(
        "{} more refused entries are not shown in full",
        entries - named
    );
    assert!(
        message.ends_with(&rest),
        "{}",
        &message[message.len() - 100..]
    );

    let different = filled("%{", "}", |n| {
        format!("\"p{n}\": {{:hex, :p, \"1\", 0, 0, 0, \"r{n}\", \"{SUM}\"}},")
    });
    let message = short_message("different reasons", || read(&different).unwrap_err());
    assert!(message.contains("`p0`") && message.ends_with("not shown in full"));

    let options = filled("%{", "}", |n| {
        format!("\"p{n}\": {{:git, \"\", \"\", [o{n}: 1, sparse: 1, 1]}},")
    });
    let message = short_message("several faults", || read(&options).unwrap_err());
    assert!(message.ends_with("not shown in full"));

    let newer = filled("%{", "}", |n| {
        format!("\"p{n}\": {{:hex,1,1,1,1,1,1,1,1}},")
    });
    short_message("newer", || read(&newer).unwrap_err());
    let twice = filled("%{", "}", |n| format!("\"p{}\": 1,", n % 2));
    let message = short_message("the same names", || read(&twice).unwrap_err());
    assert!(message.len() < 1000, "{}", message.len());
    let long = "\u{e0001}".repeat(64);
    let names = filled("%{", "}", |n| format!("\"{n}{long}\": 1,"));
    short_message("long names", || read(&names).unwrap_err());
}

#[test]
fn many_hosts_do_not_make_a_long_message() {
    let text = filled("%{", "}", |n| {
        format!("\"p{n}\": {{:git, \"https://h{n}.example.test\", \"{REV}\", []}},")
    });
    let lock = read(&text).unwrap();
    let message = short_message("hosts", || lock.check("", &[], &[443]).unwrap_err());
    let named = message.matches("`h").count();
    assert!(named > 1000, "{named}");
    let rest = format!("and {} more", lock.git.len() - named);
    assert!(
        message.contains(&rest),
        "{}",
        &message[message.len() - 100..]
    );
}

#[test]
fn a_quoted_text_is_short_and_shows_control_characters() {
    assert_eq!(quoted("plug"), "`plug`");
    assert_eq!(quoted("a\u{202e}\u{1b}"), "`a\\u{202e}\\u{1b}`");
    let most = "x".repeat(MAX_QUOTED);
    assert_eq!(quoted(&most), format!("`{most}`"));
    assert_eq!(quoted(&format!("{most}x")), format!("`{most}...`"));
    for c in ["\u{e0001}", "\u{1b}", "é", "\n"] {
        assert!(quoted(&c.repeat(9000)).len() <= MAX_QUOTED + 5, "{c:?}");
    }
}

#[test]
fn hosts_that_are_not_allowed_are_named_together() {
    let e = read(PHOENIX)
        .unwrap()
        .check("https://repo.hex.pm", &[], &[443])
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
    assert!(
        e.message.contains("`github.com`, `repo.hex.pm`"),
        "{}",
        e.message
    );
}

#[test]
fn the_hosts_needed_are_returned_sorted() {
    let allowed = ["repo.hex.pm".to_owned(), "github.com".to_owned()];
    let lock = read(PHOENIX).unwrap();
    assert_eq!(
        lock.check("https://repo.hex.pm", &allowed, &[443]).unwrap(),
        ["github.com", "repo.hex.pm"]
    );
    // The operator's own mirror, on a port the build's proxy serves.
    let mirror = ["github.com".to_owned(), "hex.example.test".to_owned()];
    assert_eq!(
        lock.check("https://hex.example.test:8443/hex", &mirror, &[8443])
            .unwrap(),
        mirror
    );
    // A repository nothing comes from is not needed.
    let only_git = read(&git(ICONS, REV, "")).unwrap();
    assert_eq!(
        only_git
            .check("https://repo.hex.pm", &allowed, &[443])
            .unwrap(),
        ["github.com"]
    );
    assert!(
        read("%{}")
            .unwrap()
            .check("", &[], &[443])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_repository_address_without_a_host_is_an_error() {
    let e = read(PHOENIX)
        .unwrap()
        .check("repo.hex.pm", &["github.com".to_owned()], &[443])
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
    assert!(e.message.contains("`repositories.hex`"), "{}", e.message);
}

/// What `read` promises of every package it returns, checked apart from its
/// own code.
fn assert_sound(lock: &MixLock) {
    let name = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.len() <= 128
            && s.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
    };
    let digits = |s: &str| s.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
    for p in &lock.hex {
        assert!(name(&p.app) && name(&p.name), "{p:?}");
        assert!(p.sha256.len() == 64 && digits(&p.sha256), "{p:?}");
        assert!(
            (1..=128).contains(&p.version.len())
                && p.version
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || ".+-".contains(c)),
            "{p:?}"
        );
    }
    for p in &lock.git {
        assert!(name(&p.app), "{p:?}");
        assert!(matches!(p.rev.len(), 40 | 64) && digits(&p.rev), "{p:?}");
        // An `@` after the host is an ordinary character of a path.
        let rest = p.url.strip_prefix("https://").unwrap();
        assert!(!rest.split('/').next().unwrap().contains('@'), "{p:?}");
        assert!(!rest.contains(['?', '#', '\\', '"', ' ', '\n']), "{p:?}");
        if let Some(sparse) = &p.sparse {
            assert!(!sparse.is_empty() && !sparse.starts_with(['/', '-']));
            assert!(!sparse.contains('\\') && sparse.split('/').all(|part| part != ".."));
            assert!(!sparse.contains(char::is_control));
        }
    }
}

/// Some entries of each form, short enough for many tries.
fn small_lock() -> String {
    format!(
        "%{{\n  \"icons\": {{:git, \"{ICONS}\", \"{REV}\", [tag: \"v2\", sparse: \"optimized\", depth: 1]}},\n  \"json_x\": {{:hex, :jason, \"1.4.5\", \"{SUM}\", [:make, :mix], [{{:decimal, \"~> 1.0 or ~> 3.0\", [hex: :decimal, repo: \"hexpm\", optional: true]}}], \"hexpm\", \"{SUM}\"}},\n  \"mime\" => {{:hex, :\"mime\", \"2.0.7-rc.1\", nil, [], [], \"hexpm\", \"{SUM}\"}},\n  \"sub\": {{:git, \"https://git.example.test/a\", \"{REV}\", [subdir: \"a/b\", ref: \"x\"]}},\n}}\n"
    )
}

#[test]
fn every_change_of_a_lockfile_is_read_or_refused_and_never_panics() {
    let judge = |text: &str| match read(text) {
        Ok(lock) => {
            assert_sound(&lock);
            let _ = lock.check("https://repo.hex.pm", &[], &[443]);
            true
        }
        Err(e) => {
            assert!(matches!(
                e.code,
                ErrorCode::RestoreUnsupportedSource | ErrorCode::RestoreLockfileVersion
            ));
            false
        }
    };
    // Every truncation; only the last line end may be missing.
    let small = small_lock();
    assert!(judge(&small));
    for end in 0..=small.len() {
        assert_eq!(judge(&small[..end]), end >= small.len() - 1, "{end}");
    }
    let mut end = 0;
    for line in PHOENIX.split_inclusive('\n') {
        end += line.len();
        assert_eq!(judge(&PHOENIX[..end]), end == PHOENIX.len(), "{end}");
    }
    let mut x: u64 = 0x5eed;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut read_well = 0;
    for _ in 0..20_000 {
        let mut bytes = small.as_bytes().to_vec();
        for _ in 0..=next() % 8 {
            let at = (next() % bytes.len() as u64) as usize;
            // Half of the bytes are ones that mean something in the text.
            bytes[at] = match next() {
                n if n % 2 == 0 => b"%{}[]\"\\:,=>#\n -"[(n >> 8) as usize % 15],
                n => (n >> 8) as u8,
            };
        }
        // A file that is not UTF-8 never reaches the reader.
        read_well += usize::from(judge(&String::from_utf8_lossy(&bytes)));
    }
    assert!((1..20_000).contains(&read_well), "{read_well}");
}

#[test]
fn nesting_and_size_have_limits() {
    // The map and the entry are two levels.
    let nested = |depth: usize| {
        let (open, close) = ("[".repeat(depth - 2), "]".repeat(depth - 2));
        format!(
            "%{{\"a\": {{:hex, :a, \"1.0.0\", nil, [:mix], {open}{close}, \"hexpm\", \"{SUM}\"}}}}"
        )
    };
    for depth in [31, MAX_DEPTH] {
        assert_eq!(read(&nested(depth)).unwrap().hex.len(), 1, "{depth}");
    }
    for depth in [MAX_DEPTH + 1, 100_000] {
        refused(&nested(depth), "nested");
    }
    refused(&"%{\"a\": ".repeat(100_000), "nested");
    let padded = |len: usize| format!("%{{}}{}", " ".repeat(len - 3));
    assert!(read(&padded(MAX_BYTES)).is_ok());
    refused(&padded(MAX_BYTES + 1), "larger than 1 MiB");
}
